# Archive format version 6, one append-only file

Status: adopted by the owner on 2026-12-02 for rezolus 6.0.0, not
implemented. A v6 build writes v6 only and copies v4 and v5 archives forward
to v6 when it opens them (§14). Before it ships, the implementation must pass,
in order, the two gates in
[the single-file container entry](journal/2026-11-18-single-file-log-container.md),
section "Acceptance gates": Gate 1, resilience, then Gate 2, performance and
size. Nothing in `src/` implements it. When
the format ships, this file replaces §2, the storage parts of §3 and §4, and §8 of
`FORMAT.md` and is deleted; the field meanings of §3.1 to §3.7 and §4's
rules stay in `FORMAT.md`; until then `FORMAT.md` describes what the crate does.

"Audit finding N" is finding N of
[the storage audit](journal/2026-11-18-storage-audit.md). "Audit
requirement N" is the requirement the container entry's section
"Requirements carried from the audit" sets for finding N; §15 lists where
this draft meets each.

Decisions are marked by who made them. "Owner" with a date is a decision the
owner made and recorded in the journal entry. "This draft" is a choice made
here, with its reason, that the owner may overturn before the format ships.
Neither gate depends on a "this draft" choice except where the gate's
criteria name it.

## 1. What changes and what does not

The model in `FORMAT.md` §1 is unchanged: an archive is sources; a source has
streams; a stream is sealed segments in `seq` order followed by a live tail of
rows; beside the sources are documents. The meaning of every catalog field
(`FORMAT.md` §3.1 to §3.7), the time model (§5), the reserved metadata keys
(§6) and writer sessions (§7) are unchanged except where this file says so.
The segment bytes stay one Parquet file each (owner, 2026-11-19, segment
encoding entry: NO-GO on changing it). The container treats them as opaque
(this draft; proposed in the container entry, not yet confirmed by the owner).

What changes is the container:

| | v5 | v6 |
|---|---|---|
| file | one SQLite database | one file of checksummed records, written only by appending |
| files on disk | archive, `-wal`, `-shm` while open; `-lock` after any write open | the archive alone, in every state |
| a commit | a SQLite transaction in `-wal`, `synchronous=FULL` | one record, then one sync (§7) |
| catalog | SQL tables, B-tree indexes | an in-memory catalog built from the newest index record and the records after it (§4) |
| writer lock | `flock` on `<path>-lock` | `flock` on the archive itself (§8) |
| reclaiming space | `auto_vacuum=INCREMENTAL`, freelist reuse | hole punching of dead records, chunked preallocation, and a dense rewrite (§10) |
| readers | one host, local filesystem (shared memory) | any host that can read the file; a record is valid when its checksums match (§8.3) |
| browser reader | an in-memory SQLite image, journal bytes rewritten | the same parser over a byte slice (§12.4) |

Schema version: 6. The version moves from SQLite's `user_version` to the
header record (§2.1).

## 2. Layout

```
file    := magic header-record record*
magic   := 0x89 'D' 'N' 'D' '\r' '\n' 0x1a '\n'        8 bytes
```

The magic follows PNG's pattern: the high-bit byte catches a 7-bit transfer,
`\r\n` and `\n` catch line-ending conversion, and `0x1a` stops a `type` on
Windows. It is not a SQLite header, so a v4/v5 build classifies a v6 file as
not SQLite (§14.5).

### 2.1 Primitives

Integers and strings are WIRE.md §3's primitives: little-endian fixed-width
`u8`, `u16`, `u32`, `u64`, `i64`; `str` is `u32` length then UTF-8; `bytes`
is `u32` length then bytes. One codec serves both documents. Further:

| name | layout |
|---|---|
| `fileid` | 16 raw bytes, minted by dendro from the OS random source; used only for `file_uuid`, `rebased_from` and `lineage_uuid` |
| `map` | `u32` count, then `(str key, str value)` pairs, keys strictly ascending by byte order |
| `opt<T>` | `u8` 0 (absent) or 1 followed by `T` |
| `blob` | `u64 offset, u32 len, u32 crc`: a byte range of the enclosing record's body, `offset` counted from the body's first byte |
| `ref` | `u64 file_offset, u32 len, u32 crc`: the same range addressed from the start of the file, used by index records |

Source and document identities (a source's `uuid` and `origin`, a document
revision's `uuid` and `supersedes`) are `str`, stored verbatim and compared by
byte equality, as v5's `TEXT` columns are. dendro mints canonical lowercase
v4 UUID text, but `add_source_with_uuid` accepts any string
(`src/writer.rs`, its doc comment) and a copy carries it unchanged, so the
format cannot assume 16 bytes.

`crc` is CRC32C (Castagnoli), the checksum LevelDB's and RocksDB's logs use,
which x86-64 (SSE4.2) and AArch64 compute in hardware. Gate 2's write
criteria include its cost.

A blob is at most 1,000,000,000 bytes: SQLite's default value limit, so every
v5 value fits and WIRE.md §2.1's 1 GiB statement stays true.

### 2.2 Record framing

Every record, including the header, has this shape. Offsets are from the
record's first byte; every record starts at a multiple of 8.

```
head    40 bytes
  0   u32  sync          0x52444e44, the bytes "DNDR"
  4   u8   kind          §2.3
  5   u8   flags         0 in this version (§2.2 on an unknown bit)
  6   u16  reserved      0
  8   u64  number        0 for the header record, one more for each record after it
  16  u64  index_offset  file offset of the newest index record before this one; 0 if none
  24  u32  meta_len
  28  u32  reserved      0
  32  u64  body_len
meta    meta_len bytes   the record's structured fields
meta_crc u32             CRC32C over head and meta
pad     0 to 7 zero bytes, so the body starts at a multiple of 8
body    body_len bytes   opaque byte strings, each named by a `blob` in meta
pad     0 to 7 zero bytes
tail    16 bytes
  0   u64  record_len    bytes from `sync` to the end of `tail`
  8   u32  meta_crc      a copy of meta_crc
  12  u32  end_sync      0x444e4452, the bytes "RDND"
```

- **Checksums.** `meta_crc` covers everything a catalog reader
  needs: kinds, numbers, lengths, the catalog fields and the blob table. Each
  blob carries its own CRC in meta. A reader that needs only the catalog
  verifies meta and never reads a body, so catalog fields are verified
  without reading segment payloads (audit requirements 2, 17 and 18).
- **Why per-blob CRCs and no body CRC.** A seal batch puts several segments
  in one record. A body-wide CRC would make fetching one 8 MiB segment read
  every segment in the batch to verify it.
- **The tail** lets a reader find the last record by reading backwards from
  the end of the file (§4.2).
- **A record is valid** when `sync`, `end_sync`, `record_len` and both
  copies of `meta_crc` check, and every blob range lies inside the body.
  Validity is framing and checksums only. A valid record that the forward
  read from an index reaches (§4.2 step 4), with an unknown `flags` bit or a
  non-zero reserved field, is refused with `Error::UnsupportedFeature`
  (§2.3), never treated as the end of the log: a writer that read it as torn
  would truncate the file there. A valid record whose meta does not hold
  its kind's layout (a string that is not UTF-8, a count past the end of
  the meta) is damage: open fails with `Error::Corrupt`, naming the record,
  wherever the record is in the log, and never treats it as the end of the
  log. A
  record whose meta decodes but names a blob outside the body is not valid;
  as the last record a forward read reaches it is the end of the log, as a
  torn body is (§2.4), and anywhere else it is damage. When records are read
  forward from an index, each `number` must also be one more than the
  previous record's. A writer sets each record's `index_offset` to the
  newest index before it; open uses a candidate's `index_offset` to find
  the index (§4.2 step 3) and does not check it on the records the forward
  read reaches. Its blobs are checked against their CRCs when read (§2.4
  says when that is required before use).

### 2.3 Record kinds

| kind | name | written |
|---|---|---|
| 1 | `Header` | once, at offset 8, at create; never punched |
| 2 | `Commit` | once per commit: a list of operations applied together (§3) |
| 3 | `Index` | periodically, and at close: the whole catalog (§4) |
| 4 | `Closed` | by a writing handle that closes cleanly (§4.4) |
| 5 | `Superseded` | as the last record of a file a rebase replaced (§10.6) |

A kind with the high bit (`0x80`) clear that a reader does not implement is
skipped. One with the bit set is refused, by kind number
(`Error::UnsupportedFeature`, a new error), and so is the archive: the state
after such a record cannot be built without understanding it. This is
WIRE.md §7's rule, applied to the file. It is how v6 gains features without a
version bump (§14.6).

**A writer refuses more than a reader does.** A writing handle that finds any
kind, operation, index section or trailing field it does not implement, high bit
or not, refuses to open the archive for writing (`Error::UnsupportedFeature`).
A writer rewrites state into index records, decides which records are dead,
and rebases; doing any of that without the unknown content would drop it.
SQLite kept an unknown column when an older build updated the row; v6 has no
equivalent, so an older build may read a newer file but not write it.

`Header` meta:

```
u16  format_version   6
u16  reserved         0
fileid file_uuid      new for every physical file: create, snapshot, rebase
opt<fileid> rebased_from  the file_uuid of the file a rebase replaced
fileid lineage_uuid   minted at create, kept by a rebase and a plain file copy; new for `snapshot_into` and `serialize`; `copy_sources_into` writes into an existing archive and leaves its lineage unchanged
u64  generation       0 at create, at an in-place or copy-forward conversion (§14.3), and for `snapshot_into` and `serialize`; the replaced file's plus one at a rebase (§10.6)
i64  created_wall_ns
str  created_by       crate name and version, e.g. "dendro 0.9.0"; provenance only
```

`format_version` is at file bytes 48 and 49 (after the 8-byte magic and the
40-byte head), so `sniff` classifies a file from its first 64 bytes without
parsing further.

`generation` orders the files of one lineage: a reader that finds another
file at its path follows it only when that file's `generation` is larger
than its own file's (§12.1). It does not wrap: a rebase of a file at
`u64::MAX` fails. `created_wall_ns` is the wall clock of the writer that
wrote the header, kept as provenance; no rule of this format
compares it.

### 2.4 Validity and the end of the log

**The log is the newest index record and the records after it.** Records
before the newest index may be punched (§10.3), so the file from the header
forward is not a contiguous run of records, and nothing scans it from the
start. Open finds the newest index from the end of the file (§4.2) and reads
forward from it; the last record that reading reaches with consecutive
numbers is the end of the log. The file can be longer than its log: a live
writer keeps zeros after it (§10.1). Bytes after the end of the log are
those zeros, a torn write, or both. Every reader ignores them. Before its first
append, the next writer finds the end by §4.2, never by scanning from the
start, and after taking the lock truncates the file there; when that
fails (on a full APFS volume a shrinking truncate does), it punches the
whole blocks after the log and truncates again, and failing that
overwrites the non-zero blocks after the log with zeros (§8.1, §10.1).
After its open, a writing handle never truncates the file: it overwrites
a failed append's bytes with zeros and keeps the length (§10.1).
Nothing is repaired before a read.

**Only the final record's blobs need checking before its meta is used.** The
writer issues each record's write only after the previous record's sync has
returned, except after a sync marker ("Synced records" below), which has no
blobs and no sync of its own. §7's sync on every platform orders the
device's writes. So a valid record followed by another valid record is
whole on disk, blobs included. A marker followed by the next record is the
exception: the two writes are unordered until the next record's sync
returns, and a power loss before then can keep the next record and lose
the marker ("A lost sync marker" below). The final valid record may have
been torn inside its body with its tail intact. A reader therefore checks every blob CRC of the final record
before it uses that record, and treats a failure as the end of the log.
Every other blob is checked when it is read; a failure there is damage or
eviction under the reader (§12.3), not the end of the log.

**Reading while written.** A writer appends a record with one `pwrite` at the
end of the log, over the zeros it keeps there (§10.1). A reader may see any
prefix of that write. It sees a partial record as
invalid (its tail is absent or wrong) and stops before it.

A reader can also see a whole record before the writer's sync of it returns.
A process kill does not remove such a record (it is in the page cache), but a
power loss can, and a sync that fails makes the writer report the commit as
failed and remove the record. v5's readers saw a commit only after SQLite's
commit, which at `synchronous=FULL` follows the WAL sync.

**Synced records.** A writer writes nothing after a commit until that
commit's sync has returned, and it overwrites with zeros a record whose
append failed before it writes past it. A writer opening a file syncs it before
its first append, so a record a killed writer left unsynced is made
durable before anything follows it. Before that sync it writes the last
record and the sync markers immediately before it again (§7, "A failed
sync"). The one record written without a sync of its own is the sync
marker: a `Commit` record with no operations, 64 bytes, that the writer
appends after a commit's sync returns. It changes no state; it puts
bytes after the commit, so a reader can take the commit as synced
without waiting for the next commit.

So a reader takes a commit with operations as synced when, read after
the commit was framed, the 4 bytes after the commit (the next record's
`sync`) are in the file and not zero, and the record at the commit's
offset is still the one framed (its `record_len` and `meta_crc` match). A
file longer than the commit does not show this: zeros the writer keeps
after the log (§10.1) follow every commit until a record is written over
them. A reader that must see only synced commits (§12.1, §13) leaves out a
last record that is a commit with operations and does not meet that test.
The bytes after the commit are read after the frame because bytes read
before it can belong to a longer commit whose sync failed, which the writer
has since zeroed and replaced with a shorter commit whose sync has not
returned. A writer's bytes after the end of its log are zeros when it
writes a record there: its open truncates anything else, or on a full
volume overwrites it with zeros (§8.1, §10.1), a failed append's cleanup
zeros it, and an extension writes zeros. So a non-zero
`sync` after a commit was written after that commit's sync returned. An image
in memory (§12.4) holds nothing back: no writer is syncing it, and a
serialized image is a complete copy. Every v6 reader opens a file with
markers, since a commit with no operations is valid. An in-memory archive
(§11.2) has no sync and writes no markers.

The test is what a reader can check, and it can take a commit whose sync
did not return success:
- A commit's sync fails (`EIO`) and the zero write or the sync that
  would remove it (§10.1) fails too. The writer reports the commit as
  failed and retries the cleanup before its next append, its next periodic
  sync check, and any write call that has no operation to commit. If it is
  killed first, or its close
  fails because the retried cleanup fails again, the next writer to open
  the file syncs it, finds the commit is the last
  record, and writes its marker. The commit is then durable and ships to
  publishers, although its caller was told it failed. If a zero write
  that failed part way zeroed some of the record, the next open drops it
  instead.
- After a power loss, a writer's open's truncate of a torn record
  (§8.1) that was not made durable can leave the file at the length it
  had before: a shorter commit the writer wrote at the truncated
  record's offset is then followed by the old record's remaining bytes,
  and a reader takes it as synced whether or not its own sync returned.

A commit with no marker after it waits until something follows it:
- A marker whose write fails is zeroed, like any failed append, and
  written again before the next record. If no record has followed the
  commit by the writer's next periodic sync check (the call that runs
  §7's full sync when one is due; `Writer` makes it every
  `CHECKPOINT_INTERVAL`, 10 s by default), that check writes the marker.
  `ArchiveMut` has no thread and makes no such call, so there the commit
  waits for the next commit, the handle's close (which appends an
  `Index` and `Closed`), or the next writer open, each of which writes
  the marker first.
- A writer opening a file whose last record is a commit with operations
  writes a marker after its open sync.
- A marker lost in a crash, or a writer killed between a commit's sync and
  its marker, leaves that commit held back from a publisher until a writer
  opens the file again.

A writer with markers on writes no record directly after a `Commit` with
operations except that commit's marker. Before any other record follows
the commit (the next commit, a carry commit (§10.4), an `Index` (§4.3,
§4.4), or a rebase's `Superseded` (§10.6)), the writer writes the
marker if it is not there yet, then the record. This covers a marker
whose write failed: its bytes are zeroed, and the next record's call
writes it again first. If that write fails, the call fails and writes
nothing else. An `Index` after a commit gets the marker too, although a
forged record after a lost `Index` head is not practical ("A forged
record after a lost head" below), so that one rule holds for every kind
of record. Writers with markers off write a record directly after a commit:
- An in-memory archive (§11.2) has no power loss, and a serialized image
  is a complete copy, so no record's head is lost apart from the rest.
- A copy written under a temporary name and renamed to its path (a
  rebase's, §10.6; a conversion's, §14.3; `snapshot_into`, §11.2) is
  synced in full before the rename. A power loss before the rename
  leaves a temporary file that no open of the path reads, and after it
  every byte the copy wrote is durable.
- An open's copy of a v4 or v5 file (§14.3) is an unlinked temporary
  file, which no open reads after the process ends.

The cost of the marker, measured as the file's growth per `Writer` tick
over 1000 ticks with no seals, before markers: 127 bytes with one 8-byte
row, 375 with a 256-byte row, 2076 with 20 streams of 64-byte rows, 4207
with a 4 KiB row, and 16449 with 100 streams of 128-byte rows. The marker
adds 64 bytes to each (50%, 17%, 3.1%, 1.5% and 0.4%) and one write, and
no sync. Markers count toward `INDEX_EVERY_BYTES` and not toward
`INDEX_EVERY_RECORDS`, so they do not make indexes more frequent by count.
Writing the marker before an `Index` that follows a commit adds 64 bytes
per such `Index`. In the runs above it adds none, by the bounds of §4.3
rather than by a new measurement: no run writes 4,096 commits or 16 MiB,
nothing but markers is punchable without seals, and the close's `Index`
follows a marker already written.
A marker written only when the writer goes idle would save the bytes while
commits arrive back to back, but a publisher would then lag one commit, and
`ArchiveMut`, which has no thread, would need a new call to write it.

**A lost sync marker.** A device keeps, in each unit of its power-fail
write atomicity, a prefix of the writes to that unit. After a commit C's
sync, its marker M, and the write of the next record R, a power loss
before R's sync returns can keep R whole and lose M wherever the two
writes touch different units: when M ends at a unit boundary, M can be
lost whole, and when M crosses one, its first unit can be lost while its
second, which holds R's head, survives. When M lies inside the unit that R
starts in, R cannot survive without M. The bytes where M was then do not
check, and R, numbered two past C, follows them. With 512-byte units this
happens for 8 of the 64 8-aligned positions of M in a sector; with 4 KiB
units, for 8 of 512.

The forward read from an index (§4.2 steps 4 and 5) treats a span that does
not check as a lost marker, and reads on past it, only when all of these
hold:
- the last record that checked before it is a `Commit` with at least one
  operation;
- the next record starts exactly 64 bytes, a marker's length, after that
  commit's end;
- that record is numbered two more than the commit, one more than the
  marker would be;
- its `index_offset` equals the commit's;
- it checks by the ordinary rules, including the blob check above when it
  is the final record. A final record that fails that check ends the log
  at the commit.

A record the writer wrote in the span changed no state. A marker is 64
bytes, and a `Commit` with any operation is at least 72. The only other
record of 64 bytes is `Closed`, which follows only an `Index` (§4.4). So
the only record of this log that fits in the span after a `Commit` with
operations is a marker, and the catalog read past it is the catalog the
writer had. The rule does not show that the record after the span is a
record of this log; see "A forged record after a lost head" below. Any
other span that does not check ends the log,
or is a record of the log after one that no longer checks (§4.2, "The end
of the log"), as before: a 64-byte span after an `Index` or after a
`Commit` with no operations, a span of any other length, and a record after
it numbered or anchored otherwise.

The record after the span is kept, with every record after it:
- After a power loss, R's sync had not returned, so R was not acknowledged.
  Keeping it gives the state of a writer killed between R's write and its
  acknowledgement, which a reader may already have seen (§2.4, "Reading
  while written").
- If R was acknowledged, its sync covered M's write, so M was durable and
  was damaged later on the medium. Keeping R is then the only correct
  result.

Nothing is written into the span. The writer's open truncates nothing
before it, and its rewrite before its first sync (§7, "A failed sync")
starts at R, since the bytes before R do not check as a marker. Later opens
apply the rule again until an `Index` written after the span becomes the
newest. A reader's refresh (§12.1) applies it when it reads forward from
its view. `verify` reports the span (§12.5). Where M lies inside the unit
of power-fail atomicity that R starts in, a power loss cannot leave the
span, so there it is media damage.

**A forged record after a lost head.** A record X written directly after a
`Commit` C with operations, with no marker between them, has its own bytes
at C's end plus 64. If a power loss loses X's head and keeps the bytes
after it, and those bytes hold a record that checks, numbered two past C
and naming C's index, the rule reads that record as the next record of
the log and applies it. In a commit those bytes are inside X's meta or
body, and a caller's string or blob can hold them; an `Index` holds
there the last bytes of its file's uuid and its counters
(`next_source_id`, the document count, its own offset), not a caller's
string or blob, so a forged record there is not practical. Without the rule the
open fails with `Error::Corrupt` on such a file (§4.2, "The end of the
log").

A writer with markers on never writes X ("Synced records" above), so the
case cannot arise in a file written by this version on. It can arise in a
file written by 0.9.0-alpha.1, 0.9.0-alpha.2 or a build before this rule,
which wrote an `Index` or a carry commit (§10.4) after C before its
marker, and after a failed marker wrote the next record where the marker
had been. It needs a caller that wrote record-shaped bytes at that
position of such a commit, and a power loss before X's sync returned,
while that build wrote X, that lost X's head and kept the rest. It is not
detected.

**Zeros.** A punched range reads as zeros (§10.3), and so do the bytes a
writer keeps after its log (§10.1). `sync` and `end_sync` are non-zero, so
zeros never read as a record.

## 3. Commit records

A `Commit` record's meta is a list of operations:

```
meta    := u32 op_count, op*
op      := u8 code, u32 len, fields      len counts the fields' bytes
```

The operations apply in order, all or none: the record is the commit. A
writer builds the list, checks it against its catalog, and writes it only if
every operation is valid there; a reader that finds a committed operation
invalid against its catalog reports the archive as damaged, naming the record
number (`Error::Corrupt`, a new error), and refuses to read past it.

Besides each operation's own conditions in §3.2, these make a commit
invalid. Each exists because open from an index (§4.2) must build the same
catalog as applying every commit from the header forward:

- A `ResetStream` or a `CarryRows` of a stream after a row of that stream in
  the same record. The index names a reset and a carry by their record
  (`Streams.rows_from`, `Streams.carry`), so open cannot tell a row before
  the operation in that record from one after it.
- A `CarryRows` whose `through_ts` is below the stream's previous carry
  since its last `ResetStream`. The index stores one carry per stream, so
  open applies only the newest, and rows the older, higher carry superseded
  would be live again.
- A carried row at or below the stream's `wal_floor`, or above
  `through_ts`. A carry restates live rows (§10.4), and such a row is not
  live (§5.1). A `WalRows` row at or below the floor is valid and not live.
- An `AddSource` whose `source_id` is not one more than the highest
  assigned, or a `DefineStream` whose `stream_id` is not one more than the
  source's highest. Ids are never reused (§3.1), and the index's
  `next_source_id` and stream list must match what a forward read assigns.

`len` lets a reader skip an operation it does not implement. The same high-bit
rule as kinds applies: an unknown code with `0x80` clear is skipped, one with
it set refuses the archive. Fields a reader does not implement after the fields it
does (a field added later to an existing operation, §14.6) are skipped by
`len`.

Every code below is one a v6 reader must implement.

### 3.1 Identifiers

- **`source_id`** is a `u32`, assigned by `AddSource` as one more than the
  highest assigned in this file, never reused. Local to the file, as today;
  the API keeps `i64` and converts with a checked conversion (audit finding
  14).
- **`stream_id`** is a `u32` per source, assigned by `DefineStream`, never
  reused. A stream name is written once, not with every row. A defined stream
  with no segment and no live row is not listed as a stream: the set of
  streams is still "has segments or live rows" (`FORMAT.md` §3.3).
- **`seq`** is a `u64` everywhere. No `as i64` exists in the format (audit
  finding 14).
- **Timestamps** are `i64`, as today.

### 3.2 Operations

| code | operation | fields | effect |
|---|---|---|---|
| 1 | `AddSource` | `u32 source_id, str uuid, opt<str> origin, map labels, map metadata, i64 clock_anchor_wall_ns, u8 complete, opt<u64> heartbeat, opt<i64> heartbeat_interval_ns` | a new source. Refused if `uuid` is held (`Error::DuplicateSource`) |
| 2 | `DefineStream` | `u32 source_id, u32 stream_id, str name` | interns a stream name |
| 3 | `WalRows` | `u32 source_id, u32 count, count × (u32 stream_id, i64 ts, i64 wall_offset, blob row)` | appends live rows (§5.1) |
| 4 | `CarryRows` | `u32 source_id, u32 stream_id, i64 through_ts, u32 count, count × (i64 ts, i64 wall_offset, blob row)` | restates a stream's live rows at or below `through_ts`; copies of them in earlier records stop counting (§10.4) |
| 5 | `Segment` | `u32 source_id, u32 stream_id, u64 seq, u64 rows, i64 first_ts, i64 last_ts, u64 dropped_leading, blob data, opt<blob> index` | inserts a sealed segment and its caller index |
| 6 | `SegmentIndex` | `u32 source_id, u32 stream_id, u64 seq, opt<blob> index` | replaces or removes a segment's caller index |
| 7 | `DropSegments` | `u32 source_id, u32 count, count × (u32 stream_id, u64 seq)` | removes segments |
| 8 | `RetireRows` | `u32 source_id, u32 stream_id, i64 through_ts` | rows of the stream at or below `through_ts` are no longer live |
| 9 | `CallerRows` | `u32 source_id, str name, u32 count, count × (i64 ts, blob row)` | appends caller rows |
| 10 | `DropCallerRows` | `u32 source_id, str name, i64 below_ts` | removes the name's rows with `ts < below_ts` that exist when it applies; rows the name gains later are not removed (§4.1, `CallerRuns`) |
| 11 | `ClockOffset` | `u32 source_id, i64 ts, i64 offset_ns` | adds an observation; ignored if one exists at `(source, ts)` (first wins, as today) |
| 12 | `DropClockOffsets` | `u32 source_id, i64 below_ts` | removes observations with `ts < below_ts` |
| 13 | `Bound` | `u32 source_id, u8 kind, str name, i64 ts` | records a bound (`FORMAT.md` §3.7); a value below the held one is ignored |
| 14 | `PatchMetadata` | `u32 source_id, map set, u32 count, count × str remove` | sets and removes metadata keys |
| 15 | `SetLabels` | `u32 source_id, map labels` | replaces the labels |
| 16 | `SetIdentity` | `u32 source_id, map labels, map metadata` | replaces labels and metadata whole |
| 17 | `SetOrigin` | `u32 source_id, str origin` | sets `origin` |
| 18 | `SetHeartbeatInterval` | `u32 source_id, i64 interval_ns` | |
| 19 | `Beat` | `u32 count, count × (u32 source_id, u64 heartbeat)` | sets each source's heartbeat counter |
| 20 | `SetComplete` | `u32 source_id, u8 complete` | |
| 21 | `PutDocument` | `str uuid, str kind, str name, opt<(str schema, blob body)> content, i64 created_wall_ns, opt<str> supersedes` | appends a revision; `content` absent is a deletion |
| 22 | `ResetStream` | `u32 source_id, u32 stream_id, opt<i64> floor` | sets the stream's `wal_floor` to `floor` (absent: no floor, as for a stream with no segment), which may lower it; no row of the stream in an earlier record is live after it (§5.1) |

Notes on the fields that differ from v5:

- **`Segment.dropped_leading`** counts rows at or below `last_ts` that the
  segment does not contain: an encoder's dropped leading run (audit finding
  15). They are retired by the seal. They cannot stay live: they are at or
  below the stream's new watermark, so no reader could read them, and no
  later segment can hold them, because a later segment's `first_ts` must be
  above this `last_ts`. v5 deletes them silently; v6 deletes them the same
  way and counts them, in the record and in the writer's health counters.
- **`PutDocument.supersedes`** names the superseded revision by `uuid`, not
  by file-local id. A document revision's `id` (`FORMAT.md` §3.6) is its
  ordinal among `PutDocument` operations in file order, from 1. A rebase
  writes revisions in the same order, so ids survive a rebase; a copy
  renumbers them, as today.
- **`created_wall_ns`** on documents comes from the writer's clock at
  millisecond resolution, as SQLite's did.
- **`ClockOffset`** pairs are stored as the caller gives them (audit finding
  16). The invariant is restated as "at most one observation per
  `(source, ts)`, each one a pair the writer or its caller reported"; v6 does
  not derive `finalize`'s pair from the newest row. This matches what v5
  does and what `FORMAT.md` §3.4 claims.

## 4. Index records and how open finds the catalog

### 4.1 Contents

An `Index` record's meta is the whole catalog as of the record before it,
as a list of sections:

```
meta     := u32 section_count, section*
section  := u16 code, u32 len, fields
```

Unknown sections follow the high-bit rule on `code`'s low byte. An index
record has no body: everything is inline or a `ref` into an earlier record.
Every section of the table below is present in every index; an index
missing one is damaged (`Error::Corrupt`). A later 6.x may add sections
(§14.6); it does not remove these. `Archive` comes before the other
sections of the table. A section a build does not know may come anywhere,
before `Archive` included; open finds `Archive` by stepping over each
section before it by its `len` (§4.2 step 3).

| code | section | contents |
|---|---|---|
| 1 | `Archive` | `fileid file_uuid` (must equal the header's), `u32 next_source_id`, `u64 document_revisions`, `u64 index_offset` (the file offset of this index record) |
| 2 | `Sources` | per source: every `AddSource` field at its current value, plus `complete` and the heartbeat fields |
| 3 | `Streams` | per source: `(stream_id, name, opt<i64> wal_floor, opt<u64 rows_from>, opt<(u64 record_offset, i64 through_ts)> carry, opt<(u64 count, i64 first_ts, i64 last_ts)> live)`; `rows_from` is the offset of the stream's newest `ResetStream` record; `live` is the stream's live rows as of the index, so `live_wal_span` and `read::catalog` read no tick record before the index; after a later `Segment` or `RetireRows` raises the floor, a reader recomputes it from the metas of the `LiveRecords` entries |
| 4 | `Segments` | per stream: `(seq, rows, first_ts, last_ts, dropped_leading, ref data, opt<ref> index)` in `seq` order |
| 5 | `LiveRecords` | ascending file offsets of every record holding a `WalRows` or `CarryRows` operation with a row that may be live |
| 6 | `CallerRuns` | per `(source, name)`: runs `(u64 record_offset, u32 op_index, i64 first_ts, i64 last_ts, u32 count, opt<i64> below_ts)` in file order; a name with no runs is not listed |
| 7 | `ClockOffsets` | per source: `(ts, offset_ns)` ascending |
| 8 | `Bounds` | `(source_id, kind, name, ts)` |
| 9 | `Documents` | every revision in id order: every `PutDocument` field, the body as a `ref` |

`Archive.index_offset` lets open tell this file's index from a copy of one:
an index record copied into a blob, of this file or another, sits at an
offset other than the one it stores (§4.2 step 3). It is in the meta, so
`meta_crc` covers it.

`wal_floor` is the stream's liveness floor (§5.1). `CallerRuns` lists the
operations, not every row: a reader fetches a run's rows from that record's
meta when it reads them, so an archive with many caller rows has a small
index.

A run's `below_ts` is its clip: its rows with `ts < below_ts` are not read.
A `DropCallerRows` sets the clip of every run of the name that exists when
it applies, or raises it, and removes the runs whose `last_ts` is below it.
A run appended later starts with no clip. So a caller row written below an
earlier drop is read, as v5's `ArchiveMut::insert_caller_rows` allows
(owner, 2026-12-03).

### 4.2 Open

1. Read the magic and the header record. Refuse another magic
   (`Error::NotAnArchive`), and a `format_version` this build does not read
   (`Error::UnsupportedSchema`). The version is read before anything else
   in the header, head flags included. Then refuse a header with a non-zero
   head `flags` bit or reserved field, or a non-zero meta `reserved` field
   (`Error::UnsupportedFeature`, §14.6), before reading any byte after the
   header record.
2. Find the last valid record: read the 16-byte tail at the end of the file,
   check `end_sync`, step back `record_len`, and check the head. If that
   fails (a torn tail, or a write in progress), search backwards in 4 MiB
   reads for an 8-aligned `end_sync` whose record checks. The cost of that
   search is the size of the torn or in-progress record: after a crash, until
   the next writer truncates it, or while the writer is writing a large seal
   batch. A live or killed writer's file ends in zeros (§10.1), so there
   the tail check fails and the search runs over the zeros of §10.1
   (§10.5 bounds them). It steps over a run of zeros by comparing 4 KiB
   blocks with zeros: `end_sync`'s last byte is not zero, so no candidate
   ends inside one. That costs a read of those bytes per open of a live
   archive.
3. Take the newest index: the candidate itself if it is an `Index`, else
   the one its `index_offset` names. A record's index lies before it, so a
   candidate that names an offset before the end of the header record or
   after itself is record-shaped bytes inside a blob: continue the search
   of step 2 before it. If no `Index` record checks at the named offset,
   set the candidate aside and continue the search before it. If the
   `Index` there is another file's, set the candidate aside as another
   file's and continue the search before it. An `Index` is another file's
   when its `Archive.file_uuid` is not the header's, or its
   `Archive.index_offset` is not the offset it was read at (a copy inside a
   blob). When the meta does not decode, only the `Archive` section is
   decoded: open finds it by stepping over the sections before it by their
   `len`, whatever their code, and decodes only its fields. If it names the
   header's `file_uuid` and the offset the index was read at, the index is
   this file's and its error is kept; set the candidate aside, not as
   another file's. If the `Archive` section does not decode or names
   another file or offset, the record is bytes inside a blob, which may
   hold anything: set the candidate aside as another file's. A candidate
   set aside on this file's undecodable index ends the open with that
   index's error (`Error::Corrupt`, or `Error::UnsupportedFeature` for a
   section or flag this build must understand) when the search finds no
   log that lands, or when "The end of the log" below takes it for a record
   of this log, unless the file's length changed ("Errors and the length"
   below). The writer refuses the file and truncates nothing.
4. Read forward from the index, checking consecutive `number`s, and
   stepping over a lost sync marker (§2.4, "A lost sync marker").
   - If the reading lands on the candidate's offset, the candidate is the
     last record found so far; go on to step 5.
   - If the reading passes the candidate's offset without landing on it, the
     candidate is inside a blob that holds record-shaped bytes; continue
     the search of step 2 before it.
   - If the reading meets an invalid record before reaching the candidate,
     set the candidate aside and continue the search before it.
   - If the search of step 2 reaches the header without a candidate that
     lands, and a candidate was set aside, restart at step 2: the writer
     may have written a newer index and punched records after the old one
     under the open (§10.3). The exception is a candidate set aside on this
     file's undecodable index (step 3), which fails with that index's
     error, subject to "Errors and the length" below. With none set aside,
     fail with
     `Error::Corrupt`: a file written by a writer always holds at least the
     index written at create.
5. Read on past the candidate to the last record that checks, with
   consecutive numbers, stepping over a lost sync marker as in step 4. Apply "The end of the log" below, and build the
   catalog from the index and the records read. Bodies are not read, except the final
   record's blobs (§2.4). The live rows are rebuilt by reading the metas,
   not the bodies, of the records the index lists in `LiveRecords`: an open
   costs those metas as well as the index and the records after it. A
   listed record that does not check restarts at step 2, as a punched
   record does; one whose meta does not decode makes the open
   `Error::Corrupt`. Gate 2's criteria R1 and R2 (opening a finished and a
   live v6 archive) decide whether a lazier form, reading those metas only
   when live rows are read, is needed.
6. Say the log ends at E, before the file length L this attempt read in
   step 2. Read the length again. If it is still L, the log ends at E. If
   it differs, read the 40-byte head at E against the new length. The log
   ends at E when that head's `sync` matches and E plus its `record_len`
   is past L, or when the record at E checks whole inside L (its frame,
   its meta and every blob of its body) and is numbered one more than the
   log's last record. Otherwise restart at step 2.
   - Why the restart: a writer punches records only after it has written
     the index that made them dead (§10.2) and then moved the file's
     length (§10.1), and within a writing handle's life the length never
     decreases. A punch after L was read therefore follows a move of
     the length after L was read, and the length differs from L (but see
     the residual cases). Records punched before the search read them
     leave an older log that checks, ends early and sets nothing aside.
   - Why a head reaching past L ends the log: the record at E is the log's
     next record and reaches past L, so it was being written when L was
     read, or the writer removed what was at E after L was read and
     wrote a longer record there. In the common case the length the reader
     read cut the record the writer was writing: no record of the log lay
     between E and L, and the log read was the file's log when L was read.
     The other case follows a failed append: the writer's write or sync of
     a record X at E returned an error, the reader read L as the end of X,
     and the writer zeroed X and appended a larger record at E. X was
     never reported as committed. In both cases the log read was the
     file's log at some instant during the open, and nothing is truncated
     wrongly.
   - Why the head's `number` and `index_offset` are not checked: a writer
     writes at E only when its log ends at E, and then writes the log's next
     record, numbered one more than the log's last record and naming the
     log's index or being an index. A punch writes nothing. So a head at E
     that reaches past L is a writer's next record whatever else it holds.
   - Why the head alone is not enough: §10.3 keeps the partial block at the
     start of a punched run, so the head of a punched record can survive
     with the rest of the record zeroed. Such a record ended at or before L,
     so its `record_len` does not reach past L, and open restarts.
   - Why a whole record at E numbered next ends the log: the search found
     no record that checked at E. A punch only zeros bytes, so a record
     that checks at E now was written there after the search read E, and
     the writer writes at E only when its log ends at E. A punched record
     does not check: a punch zeros only whole blocks, and each lies in the
     meta, which its CRC covers, or in the body, whose blobs theirs cover.
     The check costs one record's bytes, charged to the attempt's bound;
     over the bound, open restarts.
   - A log that reaches L had nothing below L punched, so a writer appending
     after it does not cause a restart. A live writer's file is longer than
     its log (§10.1), so there the log never reaches L. An index or a
     crossing of the length during the attempt then restarts it only when
     no whole record is at E yet when the length is read again. The
     journal entry's "Commits at the overwrite cost" section has the
     restart and failure rates measured under a writer at about 210 MB/s.

**Errors and the length.** An attempt that would fail with
`Error::Corrupt` or `Error::UnsupportedFeature` reads the file's length
again first. The error stands if the length is still the one read in
step 2, or if the attempt before this one restarted on an equal error
(the same variant and text). Otherwise restart at step 2. A punch under
the open follows a move of the length after a newer index (§10.1), so
the length differs, and what the attempt found may be what the punch
left: an older index this build cannot decode, now the newest that
survives, or a record of the log half removed. The next attempt reads a
length that holds the newer index, so unless that index is punched under
it in turn, it finds that index's log or its error. On a file a writer
only appends to, the next attempt finds the same error, which then
stands, with one exception, the search bound's `Error::Corrupt` below.
The residual case: a writer that punches under two consecutive attempts,
each time down to undecodable records whose errors are equal (same
variant and text), makes the open report that error. Only a reader meets
this rule: a writer holds the lock (§8.1), so no other process changes
the length while it opens.

- The search bound's `Error::Corrupt` ("The bound on the search") stands
  only if the length is still the one read in step 2; if the length
  changed, restart, whatever the attempt before found. Reason: a caller's
  blob can hold record-shaped bytes (a dendro file stored as a blob), and
  while its record is still being written each attempt can exceed the
  bound. Letting the equal-error rule apply would give a healthy file a
  non-retryable error. Cost: a file that a writer is appending to, and that
  holds both hostile nested records and an undecodable newest index, can give
  `Error::Evicted` (see "Restarts") until the writer stops, and then
  `Error::Corrupt`.
- A read inside the length read in step 2 that meets the end of the file
  means the file was shorter than that length when read: a writer
  truncated it after the length was read (a writer's open removing a
  torn tail or the zeros a previous writer left, §8.1), and may have
  appended since.
  Restart at step 2. If the length read again after the short read
  differs from the length read in step 2, the file changed during the
  attempt, as with the restarts above. If the last two attempts each read
  short of the same length, and each found the length unchanged when it
  read it again, the restart limit below reports the read error. That happens on a
  filesystem that reports a length it does not hold, or if a writer
  truncates and regrows the file to the same length within each of the
  last two attempts.

**Restarts.** After three restarts, fail with `Error::Evicted`
(retryable, §12.3) if the file changed during either of the last two
attempts (a restart of step 6 or of "Errors and the length", a short
read whose length read again differed, a record read twice in one
attempt that differs, or a restart on a record that does not check, when
the length read again differed and the record reads as punched, below),
or if the file's size or the candidate's offset differs between the last
two attempts. Otherwise, on a network filesystem, reopen the file and
try once more (the reason is §8.3's: a client's cached pages can be
stale); then fail with `Error::Corrupt`, or, when the last two attempts
each read short of a length that did not change during them, with that
read error.

Two consecutive attempts that each restart because the same record does
not check, at the same offset, fail with `Error::Corrupt` at once when
the file's length, or the offset of the last candidate, differs between
them. The record is one `LiveRecords` lists (step 5), or the record at the
end of the log that a later record of the log follows ("The end of the
log"). The last candidate is the last record of the log the attempt read,
for the first, and the later record, for the second. An attempt does not
count under this rule when two things hold: the file's length, read again
when the attempt restarts on the record, differs from the length it read
in step 2; and the record reads as punched. Such an attempt counts as one
during which the file changed, for the restart limit.

A record at offset `at` reads as punched when one of these holds, where
its extent runs from `at` to the end its head gives, cut at the offset of
the next record the attempt needs (the newest index, or the later record
of the log), and a block or range is considered only up to the length
read again rounded down to 512 bytes:

- the 512-byte-aligned block holding its first byte reads all zeros;
- its head reads all zeros, or ends past the length read again;
- the 512-byte-aligned block holding the last byte of its extent reads
  all zeros;
- for the largest power of two `bs` from 512 bytes to 1 MiB for which the
  range `[round_up(at, bs), round_down(end, bs))` of its extent is not
  empty, that range reads all zeros;
- a read of one of these meets the end of the file.

Reason: without this rule, a damaged record in a file a writer keeps
appending to gives `Error::Evicted` on every open while the writer runs,
because each attempt reads a different log. With a writer that extends
the file ahead of its log (§10.1), the length stays the same between
extensions while the log grows into the zeros, so consecutive attempts
read the same length and logs that end at different records; that is why
the last candidate is compared as well as the length. A writer punches a
record only after a newer index is in the file and the writer has then
moved the length: past every length it has had, or, at a writer's open,
down by its truncate of the tail (§8.1, §10.1). Once the length has
moved after that index, the punch can run at any later commit, at
whatever length the file then has: a run of dead records that reaches
1 MiB, and runs a failed punch left (§10.3). Those lengths are the moved
length or larger, since within a writing handle's life the length never
decreases. Say an attempt read length L. When it read L, nothing the attempt needs was punched: not the
newest index ending at or before L, not the records after it up to L, and
not the records its `LiveRecords` lists. Punching any of them needs an
index newer than that one and then a length other than L. So a record the
attempt finds punched was punched after L was read, after a move of the
length that the read again sees. This holds however many indexes the
writer writes and punches during the open, since each attempt is judged
on its own length. Consecutive attempts can meet the same punched record
on different lengths: when the newer index is itself punched under the
next attempt, that attempt falls back to the same older index. A moved
length alone does not show a punch, since a writer appending to a file
with a damaged record moves it too.

The rule never counts a record a writer replaced, so comparing the last
candidate does not let a replacement under the open reach it. Apart from
punching, a writer changes bytes only past the end of its log, which lies
past every record whose append returned (§2.4, §10.1); after a failed
sync it writes bytes before that end again, as they read. A record
that `LiveRecords` lists was appended before that index, and a record
that a later record of the log follows was appended before that later
record, so the writer never rewrites either in place. A writer's open
truncates the tail, which moves the length, and a record it removed
reads past the length read again, so it reads as punched.

§10.3 punches `[round_up(s, bs), round_down(e, bs))` of a run of dead
records `[s, e)`, for the filesystem's block size `bs`, a power of two
from 512 bytes to 1 MiB. A record the punch reached has `s <= at` and
`e >= end`, so the punch either covers its first byte, covers the last
byte of its extent, or zeros all of `[round_up(at, bs), round_down(end,
bs))`. These ranges nest as `bs` grows, and the reader does not know
`bs`, so it reads the range for the largest `bs` that leaves it
non-empty, which lies inside the range of every smaller `bs`. Records
start on 8-byte boundaries and a head is 40 bytes. A punch that ends
inside a head zeros the head's first byte and the block holding it. A
punch that starts inside a head keeps its `sync` and zeros whole 8-byte
fields, and the end the head then gives still reaches the zeroed range.
The cut at the next record the attempt needs keeps a damaged length field
from reaching the zeros a writer keeps after its log (§10.1). The writer
also zeros bytes past its log end: the zeros ahead of the log, the
cleanup of a failed append, the punch of the zeros at close, the punch
and the zero fallback of a writer's open on a full volume, and the
punches in an extension's grow fallback (§10.1). A record
they zero was never committed. An attempt that restarts on such a record
while the length moves counts as one during which the file changed,
which gives `Error::Evicted`, not `Error::Corrupt`, for a file that is
not damaged.

Cost: a damaged record that reads as punched, in a file whose length
changes during every attempt, gives `Error::Evicted` (§12.3) until the
writer stops, or writes an index that does not need the record. That is
a record whose damage zeroed its head, its first or last 512-byte block,
or the whole of one of the ranges above, and a record that already reads
that way. Row payloads are stored as written, so a long run of zeros in
a row can fill the range for the largest `bs`, whatever the record's size
or number of rows, and the record then reads as punched: with `bs`
unknown, it cannot be told apart from a record a punch reached. A commit
whose rows hold only runs of zeros shorter than that range does not.
A record whose damaged length field gives an extent that ends in zeros,
such as a punched run, before that next record also reads as punched, as
does a record whose head lies past a length read again that moved below
it. Damage that leaves none of these, such as a flipped bit in a meta or
body, gives `Error::Corrupt`. A length that returns to L during the
attempt (the residual cases below) lets a punched record count.

A writer changes the bytes of a written record in one other way: after a
failed append it overwrites that record with zeros and writes its next
record at the same offset with the same number (§2.4), at a length that
has not changed. A reader that framed the
zeroed record and then reads it again may find the record written in
its place, or bytes that no longer check. Within one attempt the reader
reads the same length, so an unchanged file reads the same bytes twice.
A difference means the file changed. The reader restarts, does not count
the record under the rule above, and counts the attempt as one during
which the file changed, so the restart limit gives `Error::Evicted`. The
restart limit gives `Error::Evicted` even when two consecutive attempts
read the same length and each meets a different replacement at the same
offset (a writer whose sync fails at least twice there), so that their
size and candidate offset are equal.

**The end of the log.** The reading of steps 4 and 5 applies §2.4's
lost-marker rule at each span that does not check, before this rule: a
span the lost-marker rule accepts is read past, so the record after it is
part of the log and is never set aside as a later record of this log, and
an open of such a file neither restarts nor reports `Error::Corrupt` on
it. Say the reading of step 5 stops at offset E, after the record numbered
n, and the index is at offset I. A candidate set aside
in steps 3 to 5 that lies at or after E is one of two things:

- bytes inside a torn final record that starts at E, whatever its head
  holds (intact with a length past the end of the file, zeroed, or
  anything else). Its body may hold a copy of any record, of this file or
  another;
- a record of this log after a record that no longer checks: punched
  under the open after a newer index was written, or damaged.

A record of this log after E is numbered above n + 1, because the record at
E would be n + 1 and it did not check. It names either I or an index
between E and itself, because an index punched under the open lies in that
gap. So if a candidate set aside at or after E, and not set aside as
another file's, is numbered above n + 1 and names I or an offset from E to
its own offset, open restarts at step 2. Otherwise the log ends at E, for a
reader and for the writer, which truncates the file there (§2.4, §8.1).

For the writer, which holds the lock, nothing is punched during its open,
and this rule never ends the log before a record of this log, so the
writer never truncates one. A reader's open can also meet records punched
before the search read them, with nothing set aside to show it; step 6
restarts that open. An index of this file whose meta does not decode is
reported (step 3), not passed over for an older log. Outside the residual
cases below, an open that returns has read a log that was the file's log
at some instant during the open.

**The residual case.** One shape of torn final record is not told apart
from what it copies. It needs a blob that holds bytes of this same file: a
record numbered above n + 1 that names I, or an offset from E to its own
offset, as a copy of a later state of this same log does (a copy of this
file taken after it grew further). Open treats it as a record of this log,
restarts, and on an unchanging file fails with `Error::Corrupt`; the writer
refuses the file and truncates nothing. A record of another file meets the
condition only if its number is above n + 1 and its `index_offset` happens
to be I or to fall in that range. A copied `Index` is never taken for this
log's: it stores an offset other than the one it sits at (step 3). §2.4's
lost-marker rule has a related residual case, "A forged record after a
lost head", in which such a copy is applied instead of refused.

**Two further residual cases.**

- An index of this file whose `Archive` section itself does not decode is
  taken for bytes inside a blob (step 3), and open may return an older
  log that survived a punch; the writer would truncate after it. Its
  `meta_crc` checks, so only a writer that wrote a malformed `Archive`
  section, or malformed section framing before it, produces it. A later
  6.x cannot produce it with a head flag that changes how an index's meta
  is laid out (compressed meta, say): §14.6 makes such a change version 7,
  which this build refuses at the header (step 1).
- For a reader only: step 6 compares lengths, so it misses a punch that
  leaves the length where the reader read it. The reader reads a length
  L that includes a previous writer's tail (the zeros it kept, a failed
  append's zeroed bytes, or a killed writer's torn record); the next
  writer's open truncates that tail, the writer writes an index, punches
  the records before it, and appends back to exactly L before the
  reader's step 6. The reader returns the older log.
- For a reader only: the length returns to a value the reader read.
  Within one writing handle's life the length never decreases (§10.1):
  the cleanup of a failed append and the close overwrite the bytes after
  the log with zeros, and only a writer's open truncates (§8.1). A punch
  of the records an index made dead runs only once the length has moved
  after that index, past every length the handle had when the index was
  written; it can run at a later commit, at a larger length, but never
  at a smaller one (§10.1, §10.3). So within one handle the length at
  and after a punch differs from every length a reader read before it.
  Across writers the length can come back, in two ways. First, the next
  writer's open truncates the file to its log, whether the previous
  handle closed or was killed. That brings the length back to a value a
  reader read when the reader read exactly the end of that log as the
  file's length, and the previous handle punched after that read. The
  length is the end of the log only when a record crossed the length
  and ended there (and it stays there when the zeros after the record
  fail: a full volume, or an I/O error), when the end of the log is one
  of the lengths the file passes through while those zeros are written
  (1 MiB per write), or when it is the length a zero write that failed
  part way left. Second, the next writer extends to exactly L before the
  reader's step 6 (no index or punch of its own is needed: the previous
  handle punched). That needs the two writers to draw the same offset
  (§10.1), 1 in 511, and to reach the same 8 MiB multiple with the same
  number of indexes since. Either way the reader's open reads an
  unchanged length: it returns the older log, or reports
  `Error::Corrupt` on a file that is not damaged. A refresh (§12.1) is
  fooled only while the file ends in zeros: a file that ends in a record
  that frames is judged by that record. After the open's truncate the
  file ends in a record, so only the second way fools a refresh, and the
  refresh keeps its view until the length moves again (the writer's next
  index or crossing).

**The bound on the search.** Two costs of one attempt, steps 2 to 6, are
bounded.

- Bytes verified: at most 8 times the file's length plus 1 MiB of meta and
  blob bytes, counting each meta checked against `meta_crc` and each blob
  checked against its CRC. Past the bound, open fails with
  `Error::Corrupt`. An undamaged file stays under it: each meta is checked at most three times (by the search or the
  forward read, again for an index's fields, and again to build the
  catalog; a commit before a lost sync marker once more, to decode its
  operations) and the final record's blobs once. Record-shaped blobs nested
  inside each other would otherwise cost the nesting depth times the
  file's length.
- Forward steps: the forward reads of steps 4 and 5 step onto each offset
  at most once per attempt. A forward read is kept, so a later candidate
  that names the same index, or an older index whose read reaches a newer
  one, reuses it. Each step but the last of each read lands on a record
  that checks, and a record is at least 64 bytes, so the steps number at
  most the file's length over 64 plus the number of indexes read from. Without this, candidates inside a torn record that each name
  the same index would each read the log forward again, at a cost of the
  number of candidates times the length of the log.

The backward search of step 2 visits each 8-aligned offset once.

So an open reads the header, the tail, one index, the records after it,
and the metas of the records the index lists in `LiveRecords`.
On a finished archive written by a rebase the last record is `Closed`, whose
`index_offset` names the index just before it, and an open is three small
reads and one index read.

### 4.3 Cadence

A writer appends an `Index` record (this draft):

- when the records written since the last index total at least
  max(16 MiB, 4 × the last index's size), or number at least 4,096;
- when `punchable_bytes` (§10.7) reaches 4 MiB, unless this writing handle
  has had a punch refused (§10.3), so that punching does not wait for the
  size bound;
- before `Closed`, unless the log already ends with an `Index` (§4.4);
- as the last record of a rebase (§10.6).

A copy that nothing reads until its writer closes it (a conversion's copy,
§14.3; a snapshot, §11.2, and its in-memory form; a rebase's copy, §10.6)
writes no `Index` after the records its creation writes until its last
records: the `Index` before `Closed`, or the `Index` that ends a rebase. An
`Index` part way through such a copy would be dead once the last one is
written, and punching the whole blocks inside it would leave a hole in a
file that is otherwise written in one pass.

The first bound limits what an open reads after the index; the factor of 4
limits index records to a quarter of the bytes written once an index is
large. These are tuning knobs; Gate 2's criteria say which results
would move them (entry, criteria R2 and S2).

### 4.4 `Closed`

`Closed` meta is `u8 finished`: 1 when every source is complete. A writing
handle writes an `Index` and then `Closed` when it closes cleanly. It tells a
reader that no writer was running at that record. It is not terminal: a
writer that opens the archive later appends after it.

A close writes no `Index` the log does not need, because a second `Index`
would make the one before it dead, and punching the whole blocks inside the
dead one would leave a hole (this draft):

- When the last record of the log is an `Index`, the close writes only
  `Closed` after it. That `Index` lists the whole log before it. This is
  the case after any `Index` the writer wrote (§4.3, a rebase in §10.6,
  `ArchiveMut::reclaim`) with nothing appended since, after a create with
  nothing appended, and when a writer opens a file whose last record is an
  `Index` and appends nothing.
- A writer that opens a file ending in `Closed` and adds no record writes
  no record when it closes; the file already ends with an `Index` and
  `Closed`.

A commit or sync marker appended after the last `Index` means the close
writes a new `Index` and then `Closed`.

In every case, including the two above, the close then cleans up the
bytes after the log without taking the file's length down (§10.1). It
overwrites the bytes of a commit that failed with zeros, skipping blocks
that read as zeros, and syncs; then it punches the whole blocks after the
log, the zeros the writer kept there, so they take no space. A closed
archive is therefore its log followed by zeros up to the length the
writer last had (§10.5 bounds them), allocated only in the block the log
ends in, or wholly where punching is refused. A reader's open of it runs
the search of §4.2 step 2 over those zeros. A failed zero write or sync
fails close. A handle that does not keep the length (a copy written under
a temporary name, §4.3) truncates the file to its log instead, with
§10.1's fallback, and releases its preallocation. A durable handle then
fully syncs the log; a failed full sync still fails close. The next
writer's open truncates the zeros as in §8.1, so a handle that opened a
closed file and added no record writes no new record and leaves the file
exactly its log.

A reader may treat the file as unchanging only while the last record is
`Closed` with `finished = 1` (audit requirement 2), and must re-check the
file's size before relying on that across a long gap.

## 5. Liveness and the rules from v5

### 5.1 Live rows and the watermark

Each stream has a `wal_floor`. A `Segment` raises it to the segment's
`last_ts` and a `RetireRows` to its `through_ts`; neither lowers it. Only a
`ResetStream` lowers it, or removes it. A row is live iff its `ts` is above
its stream's `wal_floor` (any row, when the stream has none), it is in the stream's newest `ResetStream` record or a later
one, and it is not superseded by a `CarryRows` (§10.4).

v5's rule is `ts > MAX(last_ts)` over the segments that exist now. v6 does
not recompute the floor from the segments that remain, because a v6 file
still holds the bytes of covered rows until their records are punched: if
retention dropped a stream's every segment, v5's rule applied to v6's records
would un-shadow those rows. In v5 the seal deletes them, so the question does
not arise there.

v5 lowers a stream's watermark on three paths. v6 maps the first two to an
explicit operation and does not lower it on the third:

- **Replication `Sync`** (WIRE.md §4.7; `sync_stream` in `src/writer.rs`).
  v5 seals the subscriber's own live rows at or below `at`, deletes the
  segments above `at` and every WAL row of the stream, sets the watermark to
  the newest remaining `last_ts` at or below `at` (or removes it when no
  segment remains), records the stream's newest held row as its bound, and
  holds `at` as its in-memory acceptance bound. v6: one `Commit` with
  `Bound` (the newest held row), `Segment` (the local seal), `DropSegments`
  (those above `at`) and `ResetStream` (to that `last_ts`, or absent). The
  writer's acceptance bound after it is `at`, as in v5. No `CarryRows`: v5
  keeps no WAL row.
- **`Transaction::delete_segment` of a stream's newest segment**, outside
  compaction. v6: `DropSegments` and `ResetStream` to the newest remaining
  `last_ts`, with a `CarryRows` for rows v5 keeps live. A compaction that
  replaces segments with one ending at the same `last_ts` needs no reset.
- **Retention evicting a stream's newest segments** (`evict_before` and
  related, `src/archive/sqlite.rs`). v5 deletes the covered WAL rows first, so
  the visible rows are the same with or without the lower watermark. v6 does
  not lower `wal_floor` there.

Two more paths change rows without lowering the watermark:

- **Replication `SegmentAfter`** (WIRE.md §4.8): v5 refuses a segment that
  does not follow the watermark and raises it to the new `last_ts`. v6: one
  `Commit` of `Segment`s.
- **`prune_wal`** deletes rows up to `upto_ts` and leaves the watermark where
  the segments put it. v6: `RetireRows` with `through_ts` = min(`upto_ts`,
  the stream's newest row), so a row the writer later accepts above the
  newest row is live in both.

A seal retires the rows it covers by raising `wal_floor`. No operation
deletes them. Their bytes become dead when every row in their record is dead
(§10.2).

The rules a writer applies at the call are unchanged (`FORMAT.md` §3.3): a row
at or below the watermark, at or below the stream's newest row, or at or
below its bound is dropped and counted; a resumed source refuses such a row.

### 5.2 Rules carried unchanged

Each rule below is `FORMAT.md`'s, restated against records:

- **`seq` order is time order** within a stream, no overlap: a `Segment`'s
  `first_ts` is above the `last_ts` of the segment before it by `seq`, and
  its `last_ts` is below the `first_ts` of the segment after it. A writer
  refuses a `Segment` that breaks it (v5 does not check, §3.2; v6 does,
  against the catalog it already holds). Compaction inserts a merged segment
  in the middle of a stream under its first input's `seq`, in the commit that
  drops the inputs, so the check runs after that commit's `DropSegments`.
- **`bounds`** (`FORMAT.md` §3.7): every commit that can remove a stream's
  newest row (`DropSegments`, `RetireRows`) or a caller-row name's newest row
  (`DropCallerRows`) carries a `Bound` for it in the same record.
- **Documents** are append-only; the current revision is the newest by id.
- **Caller rows** of a name are read in `(ts, position)` order, where
  position is file order, then operation order, then row order: v5's
  `ORDER BY ts, rowid`.
- **One live row per `(source, stream, ts)`**: v5's primary key on `wal`.
  A `WalRows` that would add a second is refused by the writer, as a
  constraint violation is today, whether it comes from the streaming writer
  or from `ArchiveMut::insert_wal_rows`.
- **One source per `uuid`**, and `origin`'s meaning (`FORMAT.md` §3.1).
- **Sources are never deleted.**

## 6. Every v5 in-place operation, as a record or a rewrite

| v5 operation (`src/`) | v6 |
|---|---|
| tick: `Writer::wal_tick`, `SourceWriter::wal`, `insert_wal_rows(_batch)` | one `Commit`: a `WalRows` per source, a `DefineStream` before a stream's first row, and a `Beat` if one is due. Atomic across sources; there is no per-source fallback (audit finding 13). A tick naming an unknown source is refused whole, naming the source |
| seal: `seal_batch`, `seal`, `seal_capped` (segment insert, index insert, clock observation, delete of covered WAL rows) | one `Commit`: a `Segment` per segment, then `ClockOffset`. The WAL delete becomes the raised `wal_floor`. After the sync, records whose rows are all retired are punched (§10.3). A batch that names a stream twice is deduplicated by the writer before it builds the record (audit finding 7) |
| `adopt_segment` and the version 2 `Sync` and `SegmentAfter` applies (replication) | one `Commit` each: `Segment` for `adopt_segment` and `SegmentAfter`; `Bound`, `Segment`, `DropSegments` and `ResetStream` for `Sync` (§5.1) |
| metadata: `update_metadata`, `patch_source_metadata`, `update_source_metadata` | `PatchMetadata`, in order with the ticks |
| `update_source_labels` | `SetLabels` |
| `set_source_identity`, `SourceWriter::set_identity` | `SetIdentity` |
| `writer_sessions` and `events` entries | `PatchMetadata` of those keys; the value is the whole JSON document, as today |
| `add_source`, `add_source_with_uuid` | one `Commit`: `AddSource` (with `writer_sessions` and `encoder` in its metadata), `SetHeartbeatInterval`, `Beat` (audit finding 8) |
| `resume_source` | one `Commit`: `SetComplete(0)`, `PatchMetadata` (`writer_sessions`, `events`), `SetHeartbeatInterval`, `Beat` (audit finding 8) |
| `bounds` writes: `record_stream_bound`, `record_caller_row_bound` | `Bound`, in the commit of the delete it guards |
| `clock_offset`, `insert_clock_offset` | `ClockOffset` |
| `caller_rows`, `insert_caller_rows` | `CallerRows` |
| documents: `put_document`, `put_document_if_current`, `delete_document` | `PutDocument`. The condition of `_if_current` is checked by the writer against its catalog before the record is written |
| finalize: `SourceWriter::finalize` (seal every tail, clock observation, `complete = 1`, one transaction) | one `Commit`: the tail `Segment`s, `ClockOffset`, `SetComplete(1)`. When the last writing handle closes with every source complete: `Index`, `Closed(1)`, and a rebase when §10.6's conditions at close hold |
| `mark_complete`, `mark_incomplete` | `SetComplete` |
| heartbeat: `beat`, `set_heartbeat`, the 5 s `UPDATE` | `Beat`, carried in the next tick's commit when one falls inside the interval, else a commit of its own. The reader's rule (`HeartbeatWatch`: unchanged for three intervals of the reader's clock) is unchanged |
| retention: `evict_before(_with_floor)`, `evict_streams_before(_with_floor)` | one `Commit`: `DropSegments`, `DropCallerRows` per name (the floor function runs in the writer, as today; the record holds its result), `Bound`s, `DropClockOffsets`. Then punching (§10.3). Live rows are never retired by retention, as today |
| `prune_wal`, `discard_live_rows` | one `Commit`: `RetireRows` (for `prune_wal`, through min(`upto_ts`, the newest row), §5.1), `Bound` |
| compaction: `compact`, `compact_stream` | one `Commit` per merged run: `DropSegments` of the inputs, `Segment` of the merge (no index), `Bound`. Records whose every segment was an input die and are punched; a record that also holds other streams' segments stays live until those are dropped, or until a rebase. A finished archive is rebased when the handle closes if §10.6's conditions at close hold |
| `replace_segment_index` | `SegmentIndex` |
| `insert_segment`, `insert_segment_with_index` (`ArchiveMut`, used by metriken-storage's converter) | `Segment` |
| `Transaction::delete_segment` | `DropSegments` and `Bound`; of a stream's newest segment, outside a compaction that replaces it, also `ResetStream` and `CarryRows` (§5.1) |
| `ArchiveMut::transaction` | every operation the closure issues, buffered and written as one `Commit` when it returns `Ok`; nothing is written on `Err` |
| `insert_source(_with_uuid)`, `set_origin`, `set_heartbeat_interval` | `AddSource`, `SetOrigin`, `SetHeartbeatInterval` |
| `checkpoint_passive`, `CHECKPOINT_INTERVAL`, `wal_autocheckpoint` | removed: every commit is in the file |
| `incremental_vacuum`, `reclaim_if_fragmented`, `RECLAIM_*` | replaced by punching dead records (§10.3) |
| `vacuum_into` | `snapshot_into`: a dense copy (§11.2) |
| `serialize`, `create_in_memory` | a dense image; a writer over a growable buffer (§11.2, §12.4) |
| `page_stats`, `archive_bytes`, `Overview::free_bytes` | `space_stats`: apparent, allocated, live and dead bytes (§10.7) |
| `ensure_heartbeat_columns`, `set_busy_timeout` | removed: no optional columns, no busy lock |
| `mint_uuid` (SQLite `randomblob`) | the OS random source. A reader-only build does not mint; a wasm32 build that writes (rezolus's report-save copies in the browser) enables the `wasm-js` feature, which takes them from `crypto.getRandomValues`; without it, on `wasm32-unknown-unknown` the values repeat between runs (§12.4) |

## 7. Durability: what a commit's sync is

A commit is durable when its record's sync returns. The writer issues the
next record's write only after that. The sync marker (§2.4), which has no
operations, is the one record written without a sync of its own.

| platform | per commit | at close, at finalize, and at least every `DURABLE_INTERVAL` (10 s) |
|---|---|---|
| Linux | `fdatasync` | `fdatasync` |
| macOS | `fcntl(F_BARRIERFSYNC)` | `fcntl(F_FULLFSYNC)` |
| Windows | `FlushFileBuffers` | `FlushFileBuffers` |

On macOS a filesystem that refuses `F_BARRIERFSYNC` with `ENOTSUP` or
`EINVAL` gets `F_FULLFSYNC`, and one that refuses `F_FULLFSYNC` with those
codes gets `fsync`. SQLite falls back from `F_FULLFSYNC` to `fsync` the
same way (`full_fsync` in `os_unix.c`), on any failure; v6 falls back only
on those two codes, so an I/O error is reported. On such a filesystem
neither the ordering nor the drive-cache flush of the macOS decision below
holds.

**The macOS decision (audit finding 11; this draft, for the owner to
confirm).** v5 claims power-loss durability per commit and delivers a plain
`fsync`, which on macOS flushes to the drive but not out of its cache, and
does not order writes. v6 states what it delivers:

- a commit survives the process being killed and the kernel panicking;
- on power loss, the archive loses at most the commits since the last
  `F_FULLFSYNC` (at most `DURABLE_INTERVAL` of commits), and never holds a
  later record without an earlier one, because `F_BARRIERFSYNC` orders the
  drive's writes. §2.4's final-record rule depends on that ordering.
  After a failed commit (§2.4), the periodic check first removes its bytes
  by §10.1's cleanup: overwrite them with zeros and keep the length. If
  the cleanup or its sync fails, the check
  returns the error and runs no `F_FULLFSYNC`. While the cleanup keeps
  failing, each append retries it first and fails, so no later commit
  succeeds. The commits written before the failed one stay exposed to a
  power loss until a full sync runs.

The reason not to use `F_FULLFSYNC` per commit: in the container entry's
probe (`journal/2026-11-18-single-file-log-container.md`, section
"Evidence") a tick took 4.24 ms with it against 71 us with `fsync`, on an
M4 Max. The ordering
property of `F_BARRIERFSYNC` is from Apple's `fcntl(2)` documentation, not
measured; Gate 2 measures its cost (criterion W1), and neither gate stages a
power cut. If `F_BARRIERFSYNC` makes W1 fail on APFS, the fallback is
plain `fsync` per commit. Without ordering, §2.4's final-record rule no
longer holds, so the fallback also needs a marker of the last `F_FULLFSYNC`
point and a reader rule that checks every blob after it. That marker is not
designed here; it is designed only if W1 forces the fallback.

`FORMAT.md` §1's loss bound is restated: an unclean kill loses at most the
tick queued to the writer and the one mid-commit. Ticks dropped because a
commit failed are counted and readable (a new public counter; v5's
`WriterHealth` in `src/writer.rs` is private and has none), the next
`SourceWriter::sync` of their source returns `Error::DroppedTicks`, and
the consecutive-failure count resets only on a tick commit (audit finding 5).

A directory sync (after the rename of a create, a rebase or
`snapshot_into`, at a writer's open of a rebased file, and in each
append after a rebase whose own directory sync failed, §10.6) opens the
directory and syncs it with the same call as a full sync; Windows does
not sync directories. When opening the directory fails with
`PermissionDenied` (no read permission, or a sandbox or mandatory access
control refusing it), this build does not sync it another way and the
call succeeds: failing would leave a writer that renamed into it unable
to append (§10.6). The same holds when the directory's sync fails with
`EINVAL`, `ENOTSUP` or `EOPNOTSUPP`, as on some network and FUSE
filesystems that do not sync directories; SQLite ignores the result of its
own directory sync. Such a rename survives a power loss only as far as
the filesystem's own metadata ordering makes it. Any other error from the
directory sync fails the call.

**A failed sync.** On Linux a sync that fails with `EIO` leaves the pages
writeback could not write clean, and reports the error once per open file
description that had not seen it. A later sync, on the same description or
on another opened after the error was reported, returns success without
writing those bytes unless something has dirtied their 4 KiB block again.
So a sync after a failed one does not make earlier bytes durable by itself.
The writer handles two cases:

- Within one handle, after one of its syncs fails, each later sync first
  writes again the bytes the handle kept in the log since its last
  successful sync: sync markers, and a new file's first records before its
  first sync. Every other record is synced by its own append, or removed
  when that sync fails. The handle keeps a copy of those bytes in memory;
  it does not read them back, because the kernel may have evicted the
  clean pages. A successful sync clears the copy.
- A writer's open cannot see an error reported to a killed predecessor's
  description, so before each of its syncs, until one succeeds, it writes
  again the log's last record and the sync markers immediately before it,
  read back from the file in 1 MiB pieces. A lost sync marker before the
  last record (§2.4) is not among them: its bytes do not check, so the
  rewrite starts at the last record and writes nothing where the marker
  was. A killed writer can have kept
  no other bytes in the log without a successful sync: it syncs every
  record but a marker, and writes a marker only after its commit's sync
  returned. The open framed these bytes from the page cache; if the kernel
  evicted those clean pages before the read back, the rewrite writes what
  the disk holds, and the open does not detect it.

Each rewrite overwrites bytes inside the file's length. On a filesystem
where an overwrite allocates (a copy-on-write filesystem, or APFS while
a snapshot shares the blocks), it can fail with `ENOSPC` on a full
volume, and so does the open or the sync it precedes. §10.1's
full-volume fallback, which overwrites the zeros after the log, rests on
the same assumption that an overwrite needs no new block.

## 8. Locking and opening

### 8.1 The writer

A writing handle (`ArchiveMut`, a `Writer`) opens the archive read-write and
takes `flock(LOCK_EX | LOCK_NB)` on that descriptor (unix), or `LockFileEx`
exclusive on the one byte at offset `0x7fff_ffff_ffff_fffe` (Windows; a lock
beyond the end of the file blocks no reader's reads). Then, and only
then, it checks that it locked the file now at the path, then truncates
the file to the end of its log (removing the zeros a killed writer kept
after it, §10.1, and any torn write; on a full volume it may first punch
them, or keep the length and overwrite them with zeros, §10.1 "A full
volume") and writes. After truncating it writes the last record of the
log and the sync markers immediately before it again (§7, "A failed
sync"), syncs the file, rebuilds its liveness state (§10.2) from the
catalog, and punches every whole block between the header's block and
the newest index that holds no byte of a record the newest index names,
by `ref` (the blob's record) or by record offset (`LiveRecords`,
`CallerRuns` and `rows_from`), counting each named record from its head
to its tail. `Streams.carry` is not among them: open uses its offset and
`through_ts` only to decide which listed rows are live (§5.1), so a carry's
record whose rows are no longer live is dead like any other (§10.4).
Those blocks hold dead records a crashed writer had not punched yet.
When the open has such blocks to punch and its truncate did not move the
file's length, it moves the length first (§10.1). When its truncate did
move it, the open punches with the length at the end of the log, below
the length it found, which a reader may have read before the previous
writer punched (§4.2, "Two further residual cases"). After the open the
handle never takes the length down (§10.1). Its first append
writes the zeros ahead of the log again. This build finds the records by
walking the file from the header:
it frames each record, steps over holes with `SEEK_DATA` and, after
bytes that do not frame, takes the next 8-aligned record that frames and
is numbered above the last. It punches nothing in bytes the walk could
not place in a record when they hold a byte the catalog names or an
offset the newest index lists in `LiveRecords`, or when they end after
the newest index starts. The walk reads the head, meta and tail of every
record not punched, which is the cost of a writer's open. It releases
the blocks allocated past the end of file (§10.1). If
`<path>.dendro-rebase`, with `<path>`'s symlinks resolved, exists and
its lock can be taken, it removes it (§10.6 step 1). If a `<path>-wal`,
`<path>-shm`, `<path>-journal` or `<path>-lock` is beside the archive
(left by an in-place conversion killed after its rename, or by an older
build's opener that held the replaced file, §14.3), it removes them once
`flock(LOCK_EX | LOCK_NB)` on `<path>-lock` succeeds, or at once when
there is no `-lock`. A held `-lock` leaves all four, as does a `-lock`
that is a symlink or not a regular file, or that cannot be opened for a
reason other than not existing. They belong to a replaced v4 or v5 file
(§14.3). `<path>` here is the symlink-resolved path, where SQLite
creates them, and nothing is removed unless that path still names the
file the writer locked (on unix; elsewhere the identity check reports a
match). This happens only after the file has been read as a v6 archive:
beside any other file, a `-wal` may be live. A reader's open removes
nothing.

- **A refused open writes nothing** (audit requirement 1): the lock is taken
  before any write, a refused lock closes the descriptor and returns
  `Error::InUse`, and there is no sidecar and no close-time side effect
  (audit requirement 12).
- **No `close()` drops the lock.** `flock` locks belong to the open file
  description. v6 takes no POSIX (`fcntl`) lock on the file, so `sniff`, a
  reader, or `std::fs` opening and closing the archive in the writer's
  process releases nothing. A child forked while the lock is held shares it
  until it execs or exits, as today.
- **The locked file must still be the archive.** A rebase (§10.6) renames a
  new file over the path. A second writer that opened the path before the
  rename holds a descriptor to the old file, and its `flock` succeeds once
  the first writer releases the old file. So after taking the lock, a writer
  compares `fstat` of its descriptor with `stat` of the path (device and
  inode) and reads the last record; if they differ or the last record is
  `Superseded`, it closes the descriptor and opens the path again. v5 avoids
  this case by locking a separate `-lock` file that is never replaced
  (`src/archive/lock.rs`).
- **There is no `-lock` file.** A v6 build never creates one beside a v6
  archive. It creates or takes one only beside a v4 or v5 file it converts
  in place, and removes it after the rename (§14.3).

### 8.2 Readers

A reader opens read-only, takes no lock and writes nothing. It never blocks
the writer, and the writer never waits for it. `Archive::open` opens a
finished archive and a live one the same way.

**No `immutable=1` counterpart (audit requirement 2).** v5's read open
falls back to SQLite's `immutable=1` when it cannot create the `-shm`
sidecar and no `-wal` exists (`Archive::open`, `src/archive/sqlite.rs`), and an `immutable=1`
handle reads pages an in-place edit rewrites under it. A v6 read open needs
no sidecar, no lock and no write access to the directory, so it has one mode
and nothing to fall back to. It applies the same checks to a finished
archive as to a live one. What can change under a v6 reader, and what it
sees:

- Records appended after its view: not in the view until `refresh` (§12.1).
- A punched range: zeros, which fail the blob CRC; the read returns
  `Evicted` or `Corrupt` (§12.3), never the zeros.
- A rebase: a new file renamed over the path (§10.6). A reader holding a
  descriptor keeps reading the old file, which the rebase does not punch.
- Any other byte change: fails the CRC of the meta or blob that covers it
  (§2.2, §2.4).

The `Closed` rule of §4.4 lets a reader skip re-checking its view; it never
lets it skip a CRC.

### 8.3 Network filesystems (this draft)

- **Writers on a network filesystem are refused** (`Error::NetworkFilesystem`,
  a new error):
  NFS, SMB/CIFS and 9P by `statfs` `f_type` on Linux, and any filesystem
  without `MNT_LOCAL` on macOS. Linux emulates `flock` on NFS with POSIX
  locks, so there a `close()` of another descriptor would drop the lock again
  (finding 1's mechanism), and NFS before 4.2 has neither `fallocate` nor
  hole punching. A caller can override the refusal
  (`WriterOptions::allow_network_filesystem`) and owns the consequences.
- **Readers on a network filesystem are allowed.** Correctness rests on the
  checksums: a reader never returns bytes that fail one, and a record it
  cannot verify is the end of its view. Freshness is the client's cache
  coherence (on NFS, close-to-open), so a reader of a live archive may see
  appends late, and may see a punch before the index that made the record
  dead. A blob that fails its CRC and is still in the refreshed view is
  therefore re-checked after reopening the file before the read fails with
  `Error::Corrupt` (§12.3). Not measured by either gate.

### 8.4 Windows (this draft)

Windows keeps compiling and gets the lock above. It writes the zeros ahead
of the log as other platforms do (§10.1), and uses no preallocation and no
hole punching; retention there is the rebase fallback (§10.6). No CI
runs Windows today (`.github/workflows/ci.yml`), and neither gate
measures it.

## 9. Create

Create is atomic (audit requirement 10). The writer:

1. creates `<path>.dendro-create-<16 hex>` in the archive's directory with
   `O_CREAT | O_EXCL`, and takes the writer lock on it;
2. writes the magic, `Header`, an empty `Index`, and syncs;
3. renames it to `<path>` without replacing an existing file:
   `renameat2(RENAME_NOREPLACE)` on Linux, `renamex_np(RENAME_EXCL)` on
   macOS, `MoveFileExW` without `MOVEFILE_REPLACE_EXISTING` on Windows, and
   `link` then `unlink` where none of those is supported; then syncs the
   directory.

A file under the archive's name therefore has a valid header and index, or
does not exist. A kill between steps 1 and 3 leaves the temporary file; it is
named so a person can tell what it is, nothing reads it, and it is not part
of the archive.

## 10. Space

### 10.1 The zeros ahead of the log (owner, 2026-12-09), and preallocation

**A live writer keeps the file longer than its log.** When an append would
end past the file's length, the writer writes the record and then zeros
from the record's end to the next multiple of 8 MiB (`EXTEND_CHUNK`) past
it, before the record's sync. Every later append until the next one that
crosses the length writes over zeros already inside the file, so its sync
commits no change of size. The writing handles that do this are a
`Writer` and an `ArchiveMut` on a file. The bytes after the end of the log
are zeros, or a torn write in them (§2.4); no reader takes them for a
record.

Why: Gate 2's `i1sync` measurement (journal entry, "Gate 2 results" and
"Commits at the overwrite cost") found that on ext4 and xfs an `O_DSYNC`
write of one tick's 51,200 bytes cost about 2.2x and 1.8x an overwrite
when it extended the file, and as much when it went into a
`FALLOC_FL_KEEP_SIZE` preallocation or into extents `fallocate` had
allocated inside the file's size, which the filesystem must convert to
written through its journal. The zeros are therefore written with
`pwrite`, not allocated. The cost is that a byte of the log is written up
to twice (bytes inside the file's length are written first as zeros; the
part of a record past the length, once), and once per 8 MiB of log one
commit whose sync also commits a change of size and the 8 MiB of zeros.

**The length never decreases within a handle's life** (owner,
2026-12-17). After its open, a writing handle never truncates the file.
The cleanup of a failed append (§2.4) overwrites the bytes after the end
of the log with zeros, skipping blocks that read as zeros, and syncs; the
file keeps its length. A failed zero write or sync leaves the cleanup
owed: the next append, periodic sync check or empty commit tries again,
and fails while it fails. Nothing falls back to a truncate, since a
truncate would itself take the length back to a value a reader may have
read. Overwriting allocated bytes needs no free block, so it succeeds on
a full volume where a truncate or a new zero write fails. Close cleans up
the same way and punches the zeros (§4.4). Only the writer's open
truncates (§8.1), and a handle that does not keep zeros ahead of its log
(below) truncates as before. Why: a reader's open (§4.2 step 6) and
refresh (§12.1) take an unchanged length to mean that nothing was
punched; a length that came back to a value a reader read before a
punch would look unchanged.

**The length moves past every length the handle has seen.** An extension
goes at least one block past the largest length the handle found at open
or has made since. Before a failed append's cleanup the writer reads the
file's length, which a failed write of a record or of its zeros may have
moved, and the next extension goes past that length too. When the zeros
fail, a record's own write can end at a length the handle has had (one a
failed write reached); the writer then punches nothing until the length
passes every length it has had. Once it has, the punch of the records
that index made dead can also run at a later commit: a run that reaches
1 MiB (§10.3), and runs left by a punch that failed, are punched at the
next commit whatever the length then is, which is that moved length or
larger.

**Each handle adds its own offset.** The lengths a handle extends to are
the next multiple of 8 MiB plus an offset the handle draws at random once,
a multiple of 8 from 8 to 4088 bytes, or one block past the largest
length the handle has seen when that is further (§10.5 gives the bound
on the zeros this leaves). The next writer's open truncates the file to
its log (§8.1) and starts from there, so without the offset it would
extend to the same lengths as the writer before it, and a reader that read one of those lengths before the
close would take the new writer's for no change (§4.2, residual cases;
§12.1). With it, two writers in a row reach the same length only when they
draw the same offset, 1 in 511, and also reach the same 8 MiB multiple
with the same number of indexes since.

**Every `Index` moves the length.** After an index's bytes are written, and
before its sync, the writer writes zeros past the end of the file (at
least one block) when the index did not itself cross the length. The
writer punches nothing (§10.3) after an index until the length has moved
after it; if that write fails, the length still moves where it can (see
"A full volume" below), and otherwise punching waits for the next index
or crossing. A reader's open (§4.2 step 6) and refresh (§12.1) take an
unchanged length to mean that nothing was punched under them; on a file
that grows only at an extension, this rule is what makes that true. A
writer's open that has records to punch (§8.1) moves the length first,
unless its truncate of the tail moved it; then the length is the end of
the log, below the length the open found, and the open punches there
(§4.2, "Two further residual cases").

**Close keeps the length** (§4.4): it zeros what is not zero after the
log, syncs, and punches the whole blocks after the log. A closed archive
takes the space of its log, but its apparent size is its log plus the
zeros of §10.5, until the next writer's open truncates them. A durable
handle then runs its full sync.

**Which handles do not.** An archive in memory, and a copy that writes its
index only at close (§4.3: a conversion's copy, `snapshot_into`,
`serialize`, a rebase before its rename): nothing reads those while they
are written, and writing their bytes twice would slow them. Those
preallocate instead: before an append that would cross the allocated end,
the writer allocates up to the next multiple of 16 MiB of file offset past
the append's end without moving the end of file:
`fallocate(FALLOC_FL_KEEP_SIZE)` on Linux, `fcntl(F_PREALLOCATE,
F_ALLOCATEALL, F_PEOFPOSMODE)` on macOS (owner, 2026-11-19). No xfs extent
size hint. Where `fallocate` is refused (`EOPNOTSUPP`), the writer appends
without preallocating and counts it in `space_stats`. These handles
truncate the bytes after the log at a failed append and at close, with
the fallback below. A rebase's copy releases its preallocation just
before it is renamed over the path, and from then on keeps zeros ahead
of its log and keeps the length.

A zero write that fails (`ENOSPC`, an I/O error) is counted and fails
nothing: the record is written and synced as an extending append, and the
next crossing tries again.

**A full volume.** When the zeros that would move the length after an
index cannot be written, the writer moves the length to the same target
with a growing `ftruncate`, which on Linux and macOS leaves a hole and
allocates no data block. On a full APFS volume that fails too, as does a
shrinking `ftruncate`, while a punch succeeds. So the writer then punches
the allocated zeros after the log from their end, one block and then twice
what it punched before, until a grow succeeds. Zeros past the end of the
log read as zeros whether or not they are punched, so this punch needs no
move of the length first (§4.2 step 6, §12.1). The zeros before the
punched ones stay allocated: on a volume that fills again, the next
records are written into them and the next such punch has blocks to free.
Once the grow succeeds, the length has moved past every length the handle
has had, as with zeros, and the punch of dead records runs, so retention
frees space on a full volume. Commits written into the hole allocate their
blocks, and their syncs also commit the block allocation that the zeros
avoid, until an append crosses the length and zeros are written again. If
neither the growth nor the punch succeeds, the writer punches no dead
record until a later index or crossing moves the length. The punch of the
zeros frees space only while they are allocated; once the bytes after the
log are a hole and the volume is full again, punching waits until space is
freed elsewhere.

A writer's open truncates a killed writer's file to its log (§8.1), or
removes the zeros a previous close left. So do the cleanup of a failed
append and the close of a handle that does not keep zeros ahead of its
log; a handle that does zeros instead (above). These truncates use the
following fallback. On a full
APFS volume that shrink fails with `ENOSPC` even when
it stays inside one block (measured on a 64 MiB disk image; a shrink across
blocks fails on the same volume). When the truncate or its sync fails,
the writer punches the whole blocks after the log, which are not part of
it, and truncates again. When the punch does not return `Done` or the
retry fails, the writer keeps the current length and makes the bytes
after the log read as zeros: it overwrites bytes in allocated extents
after the log with zeros, skipping blocks that read as zeros, and syncs.
Zeroing stops at the smaller of the current length and the length before
cleanup.
The bound keeps zeroing inside the file when the truncate succeeded but
its sync failed. After the open's fallback no reader's log reaches past
the end the open found. When the open's cleanup ends on the zero path,
the open punches no dead record until a later index or crossing moves the
length. After a failed append's cleanup, which zeros on a handle that
keeps the length, a reader may hold the failed record. A refresh drops it
when its tail no longer matches (§12.1). Where the zeros left its tail
and replaced other blocks, the record's meta or blobs fail their CRCs, an
open drops it as the final record (§2.4), and a read of it returns
`Evicted`.

A block that reads as zeros is not written: on the same image,
after a write into the block before a hole, the open's sync failed with
`ENOSPC`. So on a full APFS volume the open still fails when the block
before a hole holds bytes after the log that are not zeros, such as the
start of a record the killed writer was writing (measured, two runs: the
sync fails with `ENOSPC`). Truncating alone fails that open too, at the
truncate. The punch after a failed truncate leaves that same layout: a
block before a hole. So when cleanup must overwrite nonzero bytes on a
full APFS volume, the zero path is expected to succeed only when no hole
follows them; this was inferred from the open's measurement, not
measured for a failed append. A failed append's record on a handle that
keeps the length is followed by the zeros written ahead of the log, which
are allocated, unless an extension's grow fallback left a hole there.
Close punches the zeros only after its zero write is synced, for the
same reason. When the tail already reads as zeros, as at close after
successful appends, the cleanup writes nothing there and still syncs.
`the_idle_sync_zeros_a_failed_commit_on_a_full_apfs_volume`
(src/archive/v6/sim/directed.rs) runs the cleanup of a failed append on
a full APFS volume.

**Releasing preallocation.** At the close of a handle that preallocates,
after the tail cleanup, before a rebase's copy is renamed over the path,
and at every writer open (§8.1), the writer releases blocks allocated
past the end of file: those of a copy's preallocation, including one a
killed copy or a killed writer left. A handle that keeps the length
releases nothing at close, since the release cuts the file to its log. APFS ignores `F_PUNCHHOLE` past the end of
file (measured: the call returns 0 and `st_blocks` is unchanged), and ext4
ignores a punch at or past the file size, while a shrinking `ftruncate`
frees the blocks past the new end, preallocated ones included. So the
writer grows the file by one byte and cuts it back. A kill between the two
leaves one zero byte after the last record, a torn tail (§2.4). On macOS,
`F_PEOFPOSMODE` allocates from the physical end of file, so each killed
session would otherwise leave another 16 MiB allocated. Criterion S1
checks that a closed archive's allocated size is its data rounded up to a
block.

**Platforms.** The zeros are written the same way on Linux, macOS and
Windows. APFS and Windows are not measured (§8.4).

### 10.2 Dead records

The writer tracks each record's live content. A record is dead when:

- every segment it introduced has been dropped, and
- every caller index it holds (in `Segment` or `SegmentIndex`) is no longer
  its segment's current index, or its segment has been dropped, and
- every row it holds is no longer live (§5.1), and
- every caller-row run it holds has been removed by a `DropCallerRows`
  (§4.1, `CallerRuns`), and
- it holds no `PutDocument` (document revisions are kept forever), and
- an `Index` record written after it is durable, which makes its state
  operations (`AddSource`, metadata, `Beat`, `Bound`, `ClockOffset`, ...)
  redundant, and which keeps every punched record before the newest index,
  where no reader's forward scan goes (§2.4), and
- it is not listed in the newest durable index's `LiveRecords` (a record
  whose rows die after the newest index waits for the next index before it
  is punched), and
- it is not the newest `Index`, the `Header`, or the last record.

The 64 bytes where a writer's open stepped over a lost sync marker (§2.4) are
dead from that open. A block holding them is punched once every other byte in
it is dead, which for the commits beside them needs a newer index (§10.3).

A tick record holds every stream's rows at that tick, so it dies when the
slowest of those streams seals past it. `SealPolicy::default`'s `max_age` of
300 s bounds how old a stream's oldest unsealed row gets, for a caller that
checks the policy every tick (the stagger in `SegmentAccount::open_first`
only shortens each stream's first segment), so about the last 300 s of ticks
stay live until a carry (§10.4) restates their live rows. v5 keeps only
the unsealed rows of each stream. That difference, plus the records
awaiting an index, is the expected live overhead of v6, and criterion S2
bounds it.

### 10.3 Punching

After a commit that kills records is durable, the writer punches each maximal
run of dead bytes (dead records, and lost sync markers per §10.2) once the run's whole filesystem blocks total at least
1 MiB, and, after each `Index` is durable, every run of at least one whole
block: `fallocate(FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE)` on Linux,
`fcntl(F_PUNCHHOLE)` on macOS. The partial blocks at a run's two ends stay
allocated. The header's block is never punched. The block is the
filesystem's `f_frsize` when that is a power of two from 512 bytes to
1 MiB, and 4096 bytes otherwise. §4.2's "Restarts" relies on both
bounds.

Retention is the same mechanism: an eviction commit drops segments and caller
rows, their records die, and they are punched. The container entry's probe
(`journal/2026-11-18-single-file-log-container.md`, sections "Verdict on
the criteria" and "Follow-up: the writer controls its own preallocation")
measured this bound: 1.0625x of a 256 MiB working set at 20x appended, on
APFS, ext4 and xfs with 16 MiB chunks.

After each successful retention pass, the background `Writer` requests an
`Index` only when `punchable_bytes` (§10.7) totals at least 1 MiB of whole
blocks across all runs. Smaller amounts wait for a later pass or §4.3's
cadence. An explicit `ArchiveMut::reclaim` and the `Writer`'s reclaim at
clean close request an `Index` whenever any whole block is punchable. A
handle that has had a punch refused requests none of these indexes. The
probe above predates the 1 MiB minimum, which leaves less than 1 MiB of
whole blocks unpunched after a retention pass.

Where punching is refused, the writer counts it and relies on the rebase
(§10.6).

### 10.4 Carrying live rows forward (this draft)

A tick record holds a row of each stream that wrote at that tick, so it
stays live until the last of those streams seals past it (§10.2). Two
sealing patterns keep tick records live while most of their rows are not:

- A stream that is never sealed, beside streams that are, keeps every tick
  record since its first row live, and with them every other stream's
  rows.
- Streams that each seal every 300 s, at staggered times, as rezolus
  hindsight's do, keep about the last 300 s of tick records live, while
  each stream's live rows span from its last seal, about half that on
  average. In a 15-minute buffer on SystemsLab, v6 held 28.8 to 31.6 MB of
  such records for 6.6 to 8.6 MB of live rows; v5 holds only the rows
  (journal `2026-12-14-hindsight-carry.md`).

The condition counts only the records that hold live rows and nothing
else: no segment, caller index, caller-row run, document or stream's
newest reset, and not the header. A record that holds a live row and also a live segment stays live
after its rows are carried, so carrying them would only append bytes. Such
a record is counted once the other content dies, if it still holds a live
row.

When the bytes of the records holding only live rows exceed 8 MiB and
exceed 1.5 × what a carry of every live row would write, the writer appends
a `Commit` of `CarryRows`: for each stream with a live row in the oldest of
those records, its live rows up to its newest. That record and the others
holding only rows of the carried streams then die. A record that also holds
other content stays live until that content dies. What a carry writes is
counted as each row's bytes, plus 32 bytes per row (its `ts`, `wall_offset`
and blob reference) and 25 bytes per stream with a live row (the
operation's code and length, `source_id`, `stream_id`, `through_ts` and
`count`), as §3.2 encodes them.

- Once a commit's carries finish, the records holding only live rows total
  at most max(8 MiB, 1.5 × the estimate above), plus that commit. A commit
  that stops at 64 carries leaves the rest to later commits.
- A carry of every live row writes the counted bytes plus one record's
  framing, so the records it writes are under the bound and do not by
  themselves make the next carry due. The floor covers that framing and
  keeps an archive with less than 8 MiB in such records from carrying.
- Each carry rewrites live rows, so a buffer that carries appends more
  bytes. The journal entry `2026-12-14-hindsight-carry.md` measures the
  trade, and the choice of the floor.

A carry's record is live while it holds a live row, like any record.
`Streams.carry` names it, but open uses that offset and the `through_ts`
only to decide which rows of the records `LiveRecords` lists are live
(§5.1), so the name does not keep it (§8.1).

This build checks the condition after each commit. A carry commit, like
any record after a commit with operations, follows that commit's sync
marker (§2.4, "Synced records"). Each carry restates
every live row of each stream holding a live row in the single oldest
record that holds only rows, through that stream's newest live row (or its
previous carry's `through_ts`, if higher), so that record dies. One carry
can add more bytes than it frees, since a stream's rows sit in records
other streams keep live. It repeats while the condition holds and the
oldest record holding only rows is older than the first carry of this
check, at most 64 times per commit. The tests that trigger
it are in `tests/space.rs`:
`a_stream_that_never_seals_does_not_keep_every_tick_alive` and
`a_hindsight_buffer_carries_rows_from_mostly_dead_tick_records`;
`rows_in_records_that_also_hold_a_segment_are_not_carried` checks that
records holding other content do not trigger it.

### 10.5 Apparent size

Punching frees blocks, not file length. A live or crashed archive's
`st_size` grows with every byte ever appended, plus the zeros after the
log, and a copy without sparse support copies the holes as zeros. A
closed archive keeps those zeros too.

**The bound on the zeros.** This is the one statement of it; other
sections refer here. While a writer runs, after one was killed, and after
one closed, the file's length is less than 8 MiB plus 4 KiB past the
furthest byte of a record written since the file was created or a
writer last opened it, plus one block
for each index, failed append and writer open since the last append that
ended past the largest length its writing handle had seen and whose sync
succeeded (§10.1).

- The furthest byte is the end of the log, unless a failed append's
  record, whole or in part, reaches further, or a killed writer's torn
  record does. A whole record a killed writer left is in the log the next
  open finds. A failed append wrote its zeros before its sync, and the
  cleanup after it keeps that length (§10.1). After a failed
  append of a 16,776,824-byte record and a small commit, the zeros after
  the log came to 25,173,376 bytes, a little over 24 MiB.
- The largest length starts at the file's length at the handle's open,
  which after a kill is the length the killed writer left.
- Indexes written with no append in between add a block each, with no
  limit.

A closed archive keeps the zeros after its log (§4.4, §10.1), punched so
they take no space, within this bound; the next writer's open truncates
them. A copy that writes its index only at close (§4.3), a rebase's copy
included, has none. Rebasing (§10.6) gives the dense file wherever that
matters.

### 10.6 Rebase: the dense rewrite

A rebase writes the live content of the archive to a new file and renames it
over the archive:

1. While holding the writer lock on the archive, create
   `<path>.dendro-rebase` with `O_CREAT | O_EXCL` and lock it. If it exists
   and its lock can be taken, it is a stale leftover of a killed rebase:
   remove it and retry. If its lock is held, another rebase is running:
   refuse.
2. Write the magic, a `Header` with a new `file_uuid`, `rebased_from` set
   to the old one and the old `lineage_uuid`, `generation` set to the old
   one plus one, then `Commit` records holding
   the live content in this order: per source, the source, its streams,
   clock observations and bounds, live rows and caller rows; then every
   source's segments, in order of `last_ts` across all sources and streams
   (ties in order of source, stream and `seq`), so each stream's are in
   `seq` order; documents in id order last. The segments are in records
   of their own, each with at most 4 MiB of segment bytes, or one segment
   when a segment is larger. The records before and after them have bodies
   of at most 64 MiB, or one blob when a blob is larger. Then an
   `Index`, and `Closed` if the handle is closing. None of these records
   is synced when written: nothing opens the file before step 3, and a
   kill before the rename leaves only the file step 1 removes, so step
   3's sync is the one that makes them durable. A rebase with a deadline
   also syncs the file, at the per-commit strength of §7, before each
   check of the deadline after the first (below), so that the check
   counts the time to write the copy to the device.

   Retention (`evict_before`) drops a segment once its `last_ts` is below
   the cutoff, and a record is dead once none of its contents is live
   (§10.2). Segments adjacent in `last_ts` leave retention at about the
   same time, so the copy's records die in the order they were written,
   and at any time at most the record whose segments straddle the cutoff
   is partly dead, with segments that retention keeps for longer (a
   caller's later cutoff for some streams) the exception.
3. Copy the old file's mode bits (and owner, where permitted). Sync the file,
   rename it over `<path>`, sync the directory.
4. Append `Superseded { fileid new_file_uuid }` to the old file and sync it.
   A reader still on the old file reads a complete archive, and the
   `Superseded` record tells a follower to reopen by path. A reader that
   finds no `Superseded` (the writer was killed before it, or its append
   failed) also reopens when the path names another file (§12.1).

A kill at any step leaves `<path>` valid: the old file until the rename, the
new one after. The writer holds the new file's lock from step 1, so no other
writer can open the new file before this one releases it.

When it runs (in these triggers "apparent size" is the length of the log:
the zeros a live writer keeps after it, §10.1, are neither live nor dead,
and close removes them):

- **At close, when every source is complete and dead and punched bytes are
  at least 25% of the apparent size** (this draft). The rebase runs under its
  temporary name with a deadline of `REBASE_AT_CLOSE_BUDGET` (5 s). If it has
  not finished by then, the writer removes the temporary file, leaves the
  archive as it was, and counts `rebase_skipped` with the reason; the close
  then stays inside the "order of ten seconds" between SIGTERM and SIGKILL
  that `SealPolicy`'s documentation plans for (`src/seal.rs`). A finished
  archive that was rebased is dense: its apparent size equals its data, and
  an upload, a non-sparse copy or `open_bytes` reads no holes. One that was
  not keeps its holes, `space_stats` says so, and `ArchiveMut::rebase`,
  `recording upgrade` or `snapshot_into` produces the dense file. The 25%
  threshold keeps a small edit (`recording annotate`, a `mark_complete`)
  from rewriting a large archive. Criterion W3 measures the rebase rate and
  so the largest archive this rebases at close.
- **While writing, when apparent size exceeds max(1 GiB, 16 × live bytes)
  and live bytes are at most 256 MiB** (this draft). This keeps a rolling
  buffer's apparent size bounded. The cost is a pause in which the writer
  copies at most 256 MiB; the copy stops at its 5 s deadline, and the
  index, full sync, rename and directory sync after it have no deadline.
- **Where punching is unavailable**, when the bytes that are not live
  (apparent size minus live bytes: dead records, records awaiting an index,
  and framing between them) exceed max(64 MiB, live bytes), and live bytes
  are at most 256 MiB (this draft); a larger archive grows until a rebase
  on request, or at close if the conditions above hold and it finishes
  within its deadline.
- **On request**: `ArchiveMut::rebase`.

This build runs all four. `rewrite::compact` also requests one after
merging. It reads "every source is complete and dead" as every source
complete: a closing handle writes for no source after it.

The two triggers while writing run in the background `Writer`. The
writer thread checks them before it takes each message from its channel,
so a rebase never falls inside a commit, a seal or a retention pass.
Because the post-retention reclaim (§10.3) waits for 1 MiB of punchable
whole blocks, a rolling buffer appends fewer `Index` records and its
apparent size reaches trigger 1 later.
"Live bytes" is §10.7's `live_bytes`; "punching is unavailable" means
this handle has had a punch refused (§10.3), and the handle that a
rebase opens starts punching again and is refused again. Its decisions:

- **On the writer thread, between messages.** It does not overlap
  commits. While it runs, every handle's next send waits on the bound-1
  channel, as it does behind a slow commit, so the rebase's pause drops no
  tick and adds none to `dropped_ticks`. The pause shows up as append
  latency. A heartbeat (`HEARTBEAT_INTERVAL`, 5 s) falls due during a long
  pause and is written after it; a reader calls the writer stopped only
  after `STOPPED_AFTER_INTERVALS` (3) intervals without a change. One case
  after the pause does drop ticks: when the directory sync after the
  rename fails, each later append syncs the directory again and fails if
  that fails (below). A tick whose commit fails that way counts in
  `dropped_ticks`, and `MAX_CONSECUTIVE_DROPPED_TICKS` (30) in a row stop
  the writer, as after any rebase whose directory sync failed.
- **A deadline on the copy, as at close.** The copy checks
  `REBASE_WHILE_WRITING_BUDGET` (5 s, the same as `REBASE_AT_CLOSE_BUDGET`)
  before its first commit and before each commit that would take the blob
  bytes committed since the last check past 64 MiB, and stops once past
  it. Before each check after the first it syncs the file at the
  per-commit strength of §7 (step 2), so the check covers writing the
  copy so far to the device. The commits after the last check, at most
  about 64 MiB of blobs, are read from the archive and written to the
  page cache, and they, the index, the full sync that writes them back,
  the rename and the directory sync do not check the deadline. So the
  pause is at most about 5 s, plus reading those 64 MiB and writing them
  back with the index, plus the rename and the directory sync, which have
  no bound. On a device that reads and writes 20 MB/s, reading and
  writing back the 64 MiB after the last check take up to about 3.4 s
  each (computed). On macOS the per-commit sync is `F_BARRIERFSYNC`,
  which does not flush the drive's cache, and the full sync is
  `F_FULLFSYNC`, which does, so the full sync also waits for the drive to
  flush its cache, which can hold part of the earlier copy; on Linux and
  Windows the two are the same call.
- **A rebase at shutdown delays it.** A rebase that starts just before
  SIGTERM runs to its end before the writer takes the seals and the close
  queued behind it, which takes up to 5 s plus the commits after the
  last check and the steps after the copy out of the "order of ten
  seconds" that `SealPolicy` plans for.
- **A skipped rebase waits, longer each time.** One that fails before its
  rename, or runs past its deadline, is counted in `rebases_skipped` with a
  reason starting "while writing (apparent)" or "while writing
  (unpunched)", and the writer does not try again for
  `REBASE_WHILE_WRITING_RETRY` (60 s), so a condition that still holds
  does not start a copy after every message. Each further skip in a row
  doubles the wait, up to `REBASE_WHILE_WRITING_MAX_RETRY` (1 h), and a
  rebase that runs resets it. An archive whose copy never finishes in 5 s
  (a slow device) then costs a pause of about 5 s plus the commits since
  the previous check and the sync before the check that abandons it (at
  most about 64 MiB read and written back), and up to 256 MiB written to
  `<path>.dendro-rebase` and deleted, once an hour after the first hour.
  One whose directory sync fails after the rename is counted in
  `rebases`, as for any rebase, and the writer keeps writing the new
  file.
- **No interval after a rebase that ran.** The thresholds give the
  hysteresis: after a rebase the apparent size is about the live bytes, so
  trigger 1 next holds after at least 1 GiB minus 256 MiB of appends, and
  trigger 2 after at least 64 MiB of bytes that are not live.
- **The 64 MiB floor of trigger 2 is this build's.** Without it an archive
  with little live data rebases each time it appends that much again: at
  1 MiB live, every 1 MiB. With it, the file without punching is bounded
  by about live + max(64 MiB, live) bytes plus one preallocation chunk
  (§10.1) between rebases. While a rebase runs, `<path>.dendro-rebase`
  adds up to the live bytes. After the rename the old file's blocks stay
  allocated until every reader holding it has moved to the new file
  (§12.1). "Not live" counts records awaiting an index as well as dead
  ones: with punching refused no punch brings an index forward (§4.3).
- **The file is replaced.** Each rebase gives the archive a new file
  (inode) and `file_uuid` at the same path. `lineage_uuid` stays the
  same across a rebase, as it does across a plain copy of the file
  (§11.1).
- **Observed** in `space_stats` (`rebases`, `rebases_skipped`,
  `last_rebase_skipped`, `punches_refused`), in `Writer::space_stats`, and,
  with `DENDRO_SPACE_STATS=1`, in a line for each attempt with `"rebase"`
  (`"ran"` or `"skipped"`), `"rebase_trigger"` (`"apparent"` or
  `"unpunched"`), and the live bytes, copied bytes and milliseconds of a
  rebase that ran, or the reason for one that did not.

Readers and publishers follow a rebase while writing as any other: by the
`Superseded` record or the path and the header's `generation` (§12.1).
The tests are `tests/rebase_while_writing.rs`. An `ArchiveMut` the caller
drives itself does not rebase while writing.

This build also skips the rebase at close, counting it in
`rebases_skipped`, when live bytes exceed `REBASE_AT_CLOSE_MAX_LIVE`
(256 MiB). Without that limit, an archive too large to copy in the
budget would start the copy, abandon it and leave its holes at every
close, since nothing records the abandon and the condition still holds
at the next close. The limit needs no state. Measured on an Apple M4 Max
(APFS, release build, page cache warm), `rebase` of 1 GiB of live
segments took 376 to 425 ms over four runs; 256 MiB of writes at the
125 MB/s of an AWS gp3 volume's baseline would take about 2.1 s
(computed). An archive under the limit on a slower device can still run
out of budget, and then repeats the abandoned copy at each close. The
copy checks the deadline before its first commit and then at least once
per 64 MiB of blobs, before the commit that would pass it, syncing the
file before each check after the first; the commits after the last
check, the index, full sync, rename and directory sync after the copy
and the close's own `Index`, `Closed` and full sync do not check it, so a
close has no hard time bound.

Its copy
writes, per source, the source, its streams, clock observations and
bounds, live rows and caller rows; then every source's segments; and
documents last: the layout `snapshot_into` writes (§11.2), except that
the segments are in records of their own, in order of `last_ts`, of at
most 4 MiB each. The order of
step 2 is not needed for a correct archive. It resolves `<path>`'s
symlinks first, so the temporary file sits beside the archive and the
rename replaces the archive, not the link. It refuses to rebase, leaving
the archive as it was, when the resolved path no longer names the file the
writer holds locked (a link retargeted, or another file renamed over the
path) or that file has more than one hard link, whose other names would
stay on the replaced file. Both are checked before the copy and again just
before the rename. When the directory sync of step 3 fails, it skips step 4
(after a power loss that undid the rename, an old file ending in
`Superseded` would refuse every writer, §8.1), returns the error, and
keeps writing the new file; each later append syncs the directory after
its own sync and fails if that fails, until one succeeds. A writer's open of a
file whose header has `rebased_from` syncs the directory of the resolved
path too, and fails if that fails, for a rebasing writer killed after its
directory sync failed. A rebase that `rewrite::compact` requested and
that fails before the rename is counted as skipped rather than failing
the compaction; one whose directory sync fails after the rename is
counted in `rebases` only.

A consumer that follows a live archive by path keeps one `Archive` handle
and lets `refresh` move it across rebases (§12.1), rather than re-opening
the path and comparing headers itself, a change outside dendro (§14.4). A
check that accepts any file with the `lineage_uuid` it opened also accepts
a plain copy (§11.1). After a refresh, `Archive::path_refused` reports
that the path names a file the handle did not move to, or no file; the
consumer then stops following, or opens the path again. A handle on a v4
or v5 file's copy (§14.3) reports `true` from its open, and opening the
path again gives another such handle until the path names a v6 file. A
file the reader cannot open for a passing reason, such as too many open
files, also reports `true` until a refresh opens it. A chain of
`rebased_from` cannot be walked: after two rebases the intermediate file no
longer exists.

### 10.7 What `space_stats` reports

`space_stats` reports the writer's state between steps: after the punching
that followed the last durable record, never between an append and its
punching.

- apparent bytes (`st_size`), `log_bytes` (the end of the log; a live
  writer's file is longer by the zeros of §10.1), and allocated bytes
  (`st_blocks` × 512);
- live bytes (records not dead), and of those, `wal_record_bytes`: records
  live only because they hold a live row, and `oldest_wal_record_ts`: the
  newest row timestamp in the oldest such record (row time, the same clock
  as the rows);
- `awaiting_index_bytes`: records dead except that no index after them is
  durable yet, or that the newest durable index still lists in
  `LiveRecords` (§10.2);
- dead bytes not yet punched, including the 64 bytes of each lost sync
  marker (§2.4) from the writer's open, and punched bytes;
- `punchable_bytes`: the bytes of whole filesystem blocks inside maximal
  runs of dead or awaiting bytes (records counted dead or in
  `awaiting_index_bytes`, and lost sync markers per §10.2), not
  yet punched. It is what §10.3 punches once the next `Index` is durable,
  and it leaves out the partial blocks at each run's ends, which stay
  allocated. The writer keeps it as it kills and punches records;
- `last_commit_punchable_increase`: zero if the most recent record is an
  `Index` whose punching (§10.3) has run; otherwise how much the most
  recent record raised `punchable_bytes`;
- counts, for this writing handle, of refused preallocations and punches,
  rebases run, and rebases skipped at close or after `rewrite::compact`,
  with the reason.

On a file a writer opened, punched bytes start at what `SEEK_DATA` reports
as holes between the header and the end of the log, in ranges that hold no
record the catalog names.

The criteria use allocated bytes as "bytes on disk".

## 11. Copies

### 11.1 A plain copy of the file

Copying `<path>` alone gives a valid archive when the writer is not running:
the log up to the last record the copy holds whole, followed by the zeros
the writer kept after it (§10.1) if it was not closed or close used the
full-volume zero fallback. There is no sidecar to
miss, so v5's staleness bound (`CHECKPOINT_INTERVAL`) is gone. A copy of a
live archive by a tool that fixes the length before reading (`cp`, `rsync`)
can be unopenable or report live rows damaged: the writer may punch, during
the copy, the newest index the copy holds (once a newer one is durable) or a
record that index lists, and the copy reads zeros there. Use
`snapshot_into` (§11.2) to copy a live archive. A copy without sparse support
writes the holes as zeros (§10.5).

### 11.2 `snapshot_into`, `serialize` and in-memory archives

`Archive::snapshot_into(dest)` writes the archive's content as of the
reader's current view to `dest`, in the snapshot layout, under a temporary
name, and renames it without replacing (§9). The snapshot layout is §10.6
step 2's with two differences: each stream's segments are together, in
`seq` order, streams in order of source and stream id; and segments do
not have records of their own, so one record can hold the last rows or
caller rows, segments and the first documents, every record's body at
most 64 MiB (or one larger blob). It runs beside the writer
without pausing it. If a blob it needs is punched under it (§12.3), it
refreshes its view and starts again, at most three times, then fails with
`Error::Evicted`. It copies live rows before segments, for the reason in
§11.3. A snapshot keeps stream order because nothing drops segments from
it while it is read; a writer that opens one and evicts frees its records
only as each stream's newest copied segment leaves retention, until its
first rebase. A reader fetches each segment's blob with a read of its
own in either order, so the order changes where those reads land in the
file, not how many there are or how many bytes they read. `serialize`
returns the same bytes in memory. Both are exactly their log: they keep no zeros after it (§10.1).

`ArchiveMut::create_in_memory` is a writer over a growable buffer: no lock,
no sync, no punching; its `serialize` is its buffer after a rebase.

A copy made by `snapshot_into` or `serialize` has a new `file_uuid` and a
new `lineage_uuid`, and `generation` 0 (§2.3). Neither keeps the
source's lineage, so a reader of the source never compares its
generation with one of them (§12.1). A plain copy of the file (§11.1)
keeps the whole header, generation included. A `snapshot_into` or
`serialize` copy is the same format as its source with no mode to reset
(audit requirement 3).

### 11.3 `copy_sources_into` and `copy_sources_into_as_copies`

The semantics are `FORMAT.md` §3.1, §3.6 and §3.7's, unchanged: a copy
carries each source's `uuid` and refuses a held one; `as_copies` inserts a
held source under a fresh `uuid` with `origin` set to the copied source's
identity; `keep_sources`, time bounds, stream filters and column projection
behave as today; documents are carried by `uuid` with forks reported; each
carried stream's bound is recorded.

The destination is a writing handle, and the copy is one `Commit` (or one
per source, when a caller asks for that and accepts a partial copy on
failure). The source is read in one view (§12.1); if a blob it needs is
evicted under it, the copy writes nothing, refreshes its view and starts
again, at most three times, as `snapshot_into` does. Both copy the live
rows first and the segments after, because a seal followed by an index can
punch tick records under any live archive within seconds, while segments
are punched only by retention and compaction. Blobs copied verbatim keep their CRCs; the copier checks each
against its CRC as it streams it, and fails on a mismatch. The destination's
`wal_floor` for each stream is the largest `last_ts` among the segments it
received.

A v4 or v5 source is read through the v6 copy its `Archive::open` made
(§14.3). A destination opened by `ArchiveMut::open` is v6 by the time the
copy writes to it, because that open converts a v4 or v5 file in place.

## 12. Reading

### 12.1 Views

A reader's catalog is a view: the state as of one record number. Every
catalog answer comes from one view, which is `FORMAT.md` §4 rule 2 with no
transaction to hold. Each public read refreshes the view once when it is
called and answers every part of the call from that view, so one call never
mixes two views. `read_snapshot(f)` extends that to a closure: it refreshes
the view and runs `f` against it; nothing inside `f` refreshes, so every
answer `f` gets comes from one view.

`Archive::refresh` reads the records appended since the view and applies
them; a reader following a live archive calls it instead of reopening. A
view is current only while its last record is still the record at that
offset. A writer whose append failed zeros the record and writes its
next record at the same offset and number (§2.4), so a refresh compares
the last record's tail (its length and `meta_crc`, 12 bytes) with the
view's copy even when the file length has not changed, and rebuilds the
view from the newest index on a mismatch. The view's copy is the tail as
read when the open or refresh that took the record framed it; a second read
could pair one record's catalog with the tail of the record written in its
place. A view therefore never outlives
a rewrite of its last record: the next refresh drops it. The cost is one
12-byte read per refresh. If a refresh meets bytes that are not a valid
record before the end of the file, the records after its view were punched
after a newer index was written, and it rebuilds its view from the newest
index (§4.2). Those bytes can also be a record still being written, or a
torn tail, or the zeros a live writer keeps after its log (§10.1); the
refresh distinguishes them by the file's last record: it rebuilds when
that record frames and is an index past the view's end, or names one
there as its `index_offset`, and otherwise keeps its view. When the file
does not end in a record that frames, as a live writer's file does not,
it rebuilds when the file's length differs from the length read by the
open that built the view, and otherwise keeps its view: the writer moves
the length after each index and before any punch (§10.1), so while the
length is unchanged nothing after the view was punched. A view that reads
forward through appended records keeps that length, so the first refresh
after the length moves and the view has caught up opens the file again. A
`Superseded` record tells it to reopen by path: the refresh that reaches
it opens the path again, and the synced view is built again on the new
file. It takes the new file only when that file is a successor of the
old one: the same `lineage_uuid`, another `file_uuid`, a `rebased_from`,
and a `generation` larger than the old file's. Each rebase writes the
replaced file's generation plus one (§10.6), so this follows a chain of
rebases the reader missed whatever the wall clocks of the writers that
ran them read (stepped back, or another host's), and refuses a copy of
the archive renamed over the path whose generation is the reader's or
an earlier one: a copy of the reader's file, or of any file of the
lineage before it. The header's `created_wall_ns` is not compared.

The counter refuses a plain copy of the file (§11.1) renamed over the
path only while the copy's generation is at most the reader's, and each
rebase after the restore raises it by one. A copy taken at the reader's generation (a backup of the file the
reader holds, made before any later rebase), restored over the path and
then rebased by a writer, has the reader's generation plus one and is
taken: the reader then reads the copy's history, which may lack commits
it already returned. Telling that rebase from a successor needs the
header to record how far into the old file the rebase copied, which this
format does not. A copy taken at an earlier generation is refused while
its generation, raised by one at each rebase after the restore, is at
most the reader's, and taken once it passes it.

A copy written into the file the reader holds, rather than renamed over
the path (`cp backup.dendro a.dendro` onto an existing path, `rsync
--inplace`), truncates and rewrites that file. The path still names the
held file, so no successor check runs; the refresh finds the view's last
record gone and opens the file again from its newest index. No writer
changes a file's `file_uuid` or `generation` (a rebase and a conversion
write a new file and rename it over the path), so when that open reads a
`file_uuid` or `generation` other than the view's, the refresh returns
`Error::Evicted` and keeps its view. Every later read of the handle
returns `Evicted` too, and so does a publisher on it; opening the path
again reads the copy. A copy of the held file itself has its `file_uuid`
and `generation` and is not told apart from the writer's own rewrites:
the reader reads it from its newest index, and may lose commits it
already returned.

A file that is not a successor, or whose header does not read
(including a header with flags this build does not support), leaves the
handle on the old file. A successor whose log does not open makes the
refresh return that error, and the next refresh
tries again. While a `read_snapshot` runs, the handle stays on the old
file.

A rebase can stop after its rename and before `Superseded` is in the old
file: the writer is killed, or the append fails. The old file then ends
without `Superseded` and gets no more records. So each refresh of a reader
opened by path also compares the device and inode of the file it holds
with those the path names now (one `fstat` and one `stat`), and when they
differ it opens the path again by the same rules as for `Superseded`.
A reader that stays on its file because the path names a file that is
not a successor sees no later commit, and its refresh returns no error;
the caller opens the path again to read the file there.
`Archive::path_refused` returns `true` after such a refresh, and after a
refresh that finds the path missing (on unix), so the caller can tell
this case from a file with no new commit. It returns `true` from the
open for a handle on a v4 or v5 file's copy (§14.3), which never follows
its path. Until the caller opens the path again, each refresh of that
reader, and each publisher call on it, costs more than the `fstat` and
`stat`: when the path is missing, an `open` that fails; when the path
names a file that is not an archive, of another lineage, or not a
successor, an `open` of that file, a read of its header, and a `close`;
when the path names a successor that ends in `Superseded`, an open of
that file from its newest index. On platforms without inode numbers
(Windows) the comparison is skipped, and such a reader moves only on
`Superseded`.

A reader reads the same file the writer writes, so it can see a commit as
soon as the commit's write lands, before the writer's sync returns. If the
sync then fails, the writer reports the commit as failed and later
zeros and rewrites that record, and the commit disappears from the
reader's next view. A reader therefore can see a commit appear and then
disappear.

`ArchivePublisher` reads a second view, the synced view, kept beside the
handle's own. It is built and refreshed by the same rules, except that a
last record that is a commit with operations is left out unless, read
after the record was framed, a non-zero `sync` follows the record and the
record at its offset is still the one framed (§2.4, "Synced records"). An
image in memory (`open_bytes`) leaves nothing out. Every frame the publisher builds comes
from that view, so it ships only commits the view takes as synced: a
commit whose sync failed and which the writer zeroed is never framed,
and the commit the writer writes in its place is. §2.4 lists the cases
where a commit whose sync failed is taken as synced. The synced view lags the handle's view by
at most that one record, and the handle's own view is unchanged by a
publisher's call. A writing handle's catalog takes a commit only after the
commit's sync returns, so on a writing handle the two views are one.

A held view costs memory only. v5's warning that a held snapshot stops
checkpoints has no counterpart.

### 12.2 The read API

The methods rezolus reaches through metriken-storage's `DendroCatalog` keep
their signatures: `Archive::open`, `open_bytes`, `sniff`, `sniff_bytes`,
`read_sources`, `all_streams`, `read_segment_meta`, `read_segment_bytes`,
`segments_overlapping`, `read_snapshot`, `read_segment_indexes`, `live_wal`,
`segment_span`, `live_wal_span`, `caller_row_streams`, `read_caller_rows`,
`last_caller_row_at_or_before`; and `HeartbeatWatch`. `sniff` and
`sniff_bytes` return `Sniff::Stamped { version: 6 }` for a v6 file:
metriken-storage accepts a file as an archive only when they return
`Stamped` (its `catalog.rs`, `is_archive`). Catalog questions are
answered from memory; segment, row and caller-row bytes are `pread`s of the
referenced ranges, checked against their CRCs.

### 12.3 Evicted under the reader

A blob read that fails its CRC is re-checked against a fresh open of the
file, built beside the view the read answers from; that view is not
changed. If the fresh view holds the item at the same range and the bytes
still fail, the archive is damaged (`Error::Corrupt`). If the fresh view no
longer holds the item, or holds it at another range, the read fails with
`Error::Evicted` (a new error; retryable: refresh and ask again). The same
rule applies inside and outside `read_snapshot`, so damage is never
reported as retryable.

Bytes under a view change only when a writer removes a failed append (it
zeros it, §10.1), or when it opens a file whose tail is torn (§8.1). A torn tail is never in a view: its framing does not check, or it
fails the check of the final record's blobs (§2.4), so a view ends before
it. Bytes under a view also change when a writer punches (§10.3): a record
dies only once a commit after it has dropped what it held and an index
after it is durable, so a view taken before that commit can still name
it. So a read outside `read_snapshot` returns `Evicted` only when, between
its refresh and its read of a blob, the writer removed the record holding
that blob after a failed write or sync, or punched it. Inside
`read_snapshot` the window runs from the snapshot's refresh to the read.
A rebase does not change the old file's bytes before its `Superseded`
record, so a reader still on the old file reads its view's answers there.
Another archive copied into the held file in place changes its bytes
too; when its `file_uuid` or `generation` differs from the view's, the
refresh that sees it returns `Evicted` (§12.1).

On a network filesystem a reader should reopen the file and re-check once
more before reporting `Corrupt` (§8.3); this build does not do that yet.
v5's snapshot isolation kept evicted pages readable until the snapshot
ended; v6 does not.

### 12.4 `open_bytes` and wasm32

`Archive::open_bytes(Vec<u8>)` of a v6 image runs §4.2 over the buffer, and every blob read
is a slice of it. No SQLite, no journal-mode rewrite, no copy into another
allocator. A live or crashed archive's bytes read the same as on disk, holes
as zeros, and the zeros after its log (§10.1) are stepped over as on disk. The v6 reader is pure Rust, so a wasm32 build that reads only v6
needs no C toolchain. A build that accepts v4 or v5 images keeps SQLite there,
to copy them forward in memory before reading (§14.3).

Writing on `wasm32-unknown-unknown` (`ArchiveMut::create_in_memory`,
`serialize`) works in memory. `snapshot_into` writes a temporary file beside
its destination, and std has no filesystem on that target, so it returns an
error there. The writer takes no reading
of `Instant` there, because `Instant::now` panics on that target and an
in-memory writer has no sync to time. The wall clock and the identities
depend on the crate's `wasm-js` feature:

- With `wasm-js`, identities come from `crypto.getRandomValues` (getrandom
  0.2's `js` backend), and wall-clock times (the header's
  `created_wall_ns`, a document's `created_wall_ns`, the `ts` of the
  publisher's `SourceUpdate`) from `Date.now()`, at millisecond resolution.
  Both need a JavaScript host with wasm-bindgen: a browser or Node.js. No
  `RUSTFLAGS` are needed.
- Without it, those wall-clock times are 0, since `SystemTime::now` panics
  on that target. Identities repeat between runs: `random_bytes` falls back
  to `RandomState` keys, which std seeds there from a stack and a heap
  address that are the same in every run of one build. Two sessions'
  images then share `file_uuid`, `lineage_uuid` and source uuids.

A browser build that saves images enables `wasm-js`. `tests/wasm_write.rs`
runs under Node.js. With the feature it asserts that two archives created
in one run have different `lineage_uuid`s and that a document's
`created_wall_ns` is not 0; without it, that the same value is 0. It prints
the lineage and a minted uuid, so a person can compare two runs to see that
they repeat without the feature.

Because a blob is at a known file offset, a reader over HTTP range requests
(the tail, the index, then segments) is possible. Not built or measured.

### 12.5 `verify`

- `Depth::Quick`: framing and `meta_crc` of every record from the newest index
  to the end of the handle's view (a writer may have appended more since);
  the catalog they build matches the handle's; every reference
  falls inside the log; the rules of §5.1 and §5.2 hold in the catalog; and
  every blob a read can return (segments, their indexes, live rows, caller
  rows, document bodies) matches its CRC. That reads every live byte, as
  v5's `quick_check` read every page, so blob damage is found at this depth.
- Either depth: a lost sync marker (§2.4) is reported as
  `Problem::LostSyncMarker` with the marker's offset, not as damage. The
  marker carried no data, so no data was lost. `Depth::Quick` reports the
  ones the open read past, after the newest index; `Depth::Full` also
  reports those before it, by the same rule applied to the walk below. Like
  any problem, it makes `Report::is_sound` false.
- `Depth::Full`: also every record from the header forward that is not
  punched checks, decodes and is numbered one after the record before it,
  so damage in a dead record is found too. Two records with a punched range
  or a lost sync marker between them need not be numbered consecutively. A byte range between
  two records that does not frame passes only when it holds at least one
  whole block (the filesystem's `f_frsize`, the block the writer punches)
  and every whole block in it is a hole the filesystem reports
  (`SEEK_DATA`) or reads as zeros: a punch frees whole blocks, and only the
  partial blocks at the range's ends keep the bytes of the records the
  punch cut. Damage that leaves a nonzero byte in a whole block of such a
  range is reported. A damaged record whose whole blocks all read as zeros
  cannot be told from a punched one and passes. The block is the verifying
  handle's: `f_frsize` of the filesystem it reads, 4096 for an image in
  memory. Verified where that block is larger than the one the writer
  punched with (a copy on another filesystem, or an image of a file punched
  in blocks larger than 4096), a healthy file's punched range can hold a
  whole block of a cut record's bytes and is reported. The `index_offset`
  chain is not walked separately in this build; the record walk covers
  every index.
- Either depth, on a reader: a writer in another handle punches what a
  newer index stops listing (§10.3), so the handle's view can name bytes
  that are gone. When the view has problems and a fresh open finds an
  index past the view's end, `verify` refreshes and verifies again, up to
  three views. The same problems in two views in a row are reported.
  Inside `read_snapshot`, whose view does not move, and after three views
  with differing problems, it returns `Evicted`, as a read does (§12.3).
  Problems in a view the file has not moved past are reported.

## 13. The replication stream

WIRE.md does not change, and neither does its protocol version. Frames carry
sources, rows, segments, caller rows, clock observations and source updates,
which are the same values in v6; the wire never carried SQLite pages. The
publisher reads through the `Archive` read API (§12.2), and the subscriber
writes through `Writer` and `ArchiveMut`, whose operations map as in §6.
The publisher reads the synced view (§12.1), so it sends a replica no row
of a commit the view does not take as synced (§2.4 lists where that differs
from the commits whose writer sync returned success). The sync point is
read from the file (§2.4, "Synced records"), so a publisher in another
process than the writer follows the same rule. A writer killed between a
commit's sync and its marker holds that commit back from the publisher
until a writer opens the file again.
A subscriber that resumes into a v4 or v5 archive converts it in place when
its `Writer` opens it (§14.3). A publisher over a v5 archive that an older
build is still writing publishes the snapshot its `Archive::open` copied, and
follows later commits only after reopening.

Two passages of WIRE.md name SQLite, and both change in wording only:

- §2.1: "A segment's parquet file and its caller index are separate SQLite
  values, each up to SQLite's default limit of 1,000,000,000 bytes." becomes
  "separate blobs, each up to 1,000,000,000 bytes (FORMAT.md)". The limit is
  the same (§2.1 here).
- §3: "Every timestamp is an `i64`, matching the archive (`FORMAT.md` §3):
  SQLite's ..." keeps the `i64` and drops the reason, which no longer
  applies to v6.

§4's "one kind per table in the set `rewrite` copies" describes catalog
parts v6 still has (sources, caller rows, rows, segments, clock
observations), so it stays true.

A publisher could later tail records directly instead of polling the catalog;
that optimisation needs no format change.

## 14. Migration and compatibility

### 14.1 What a v6 build writes (owner, 2026-12-02)

A v6 build writes v6 only. Every archive it creates is v6, and no path in it
creates a v4 or v5 archive or appends to one. It reads a v4 or v5 file only to
copy it forward to v6, and it does that automatically when the file is opened
(§14.3), as rezolus's viewers convert a `.rez` recording when they load one
(`crates/rez/src/legacy.rs` in the rezolus repository).

A v6 build adds no row to a v4 or v5 file. It changes one in two ways. An
in-place conversion (§14.3) runs SQLite's recovery and checkpoint, sets the
file's `user_version` to 1004 or 1005 so that an older build holding it open
refuses it, then renames the v6 copy over it. It refuses a file that
another hard link names.
The copy-forward's read open (§14.2) adds no byte to the source file. Its
read-only SQLite connection may create `-wal` and `-shm` beside the file and
leaves them there (owner, 2026-12-03).

rezolus's readiness entry (`docs/journal/2026-10-08-6-0-release-readiness.md`
in the rezolus repository, decision 8) plans no change to the `.dendro`
layout after 6.0.0, and the owner decided on 2026-12-02 that rezolus 6.0.0
ships on v6. So the dendro release rezolus 6.0.0 pins writes v6.

### 14.2 Reading v4 and v5 for the copy-forward (owner, confirmed 2026-12-02)

Every copy-forward reads its source through SQLite. The in-place conversion
opens it read-write under SQLite's exclusive lock (§14.3) and never takes
the `immutable=1` path. `Archive::open`'s conversion and
`rewrite::copy_forward` open it as `Archive::open` does at fd5f378, with the
changes below. The owner confirmed these rules, and the costs listed after
them, on 2026-12-02.

A v4 or v5 file can still be written by a build older than v6 (dendro 0.8.x
and earlier, so rezolus 5.x and the 6.0 pre-releases), through the same path
or through another mount. A copy read through `immutable=1` while such a
writer rewrites pages can be torn (audit finding 2). rezolus 6.0.0's GO
criteria require finding 2 removed or fixed (its readiness entry, "dendro
storage audit findings 1 and 2"), so the read open changes in three ways:

- It falls back to `immutable=1` only when neither a `-wal` nor a
  `-journal` exists beside the archive's symlink-resolved path
  (`std::fs::canonicalize`, the path the `-lock` rule below uses), and
  `statvfs` on the file reports `ST_RDONLY`. Today's check looks for the
  `-wal` beside the path as given (`sidecar_exists`,
  `src/archive/sqlite.rs`), which misses one behind a symlink, and does
  not look for a `-journal`, which a writer killed mid-commit leaves
  beside a copy in `journal_mode=delete` (audit finding 3); `immutable=1`
  ignores both and reads the archive short or torn. The fallback is
  entered, as today, when the read-only open fails with `SQLITE_READONLY`
  or `SQLITE_CANTOPEN` (`is_readonly_media`): a WAL archive whose `-shm`
  cannot be created, or a rollback-mode copy with a hot `-journal`
  (`SQLITE_READONLY_ROLLBACK`). On a writable filesystem such an open is
  refused with the SQLite error. Windows has no `statvfs` and gets no
  `immutable=1` fallback.
- Only on the fallback path (the open failed as above and `statvfs`
  reports `ST_RDONLY`), and before the `-wal` and `-journal` check and the
  `immutable=1` open, it opens the `-lock` file `O_RDONLY` if it exists
  and takes `flock(LOCK_SH | LOCK_NB)` on it. The `-lock` file is the one
  beside the archive's symlink-resolved path (`std::fs::canonicalize`),
  which is where `WriterLock` puts it (`src/archive/lock.rs`). If that
  lock is held exclusively, the open is refused with `Error::InUse`; if
  the `-lock` file exists and cannot be opened, or `flock` fails for
  another reason (such as `ENOLCK`), the open is refused. The shared lock
  is held until the copy-forward has finished reading the source, its
  comparison included (§14.3). A writer from dendro 0.8.0 to 0.8.x, and a
  v6 build's in-place conversion (§14.3), take that lock exclusively, so an
  edit by an older build, or a conversion, through another mount is refused
  with `Error::InUse` while the copy reads. Any other read open takes no
  `flock`, so a v6 reader does not stop an older build's writer from
  starting on a writable filesystem; there SQLite's read transaction keeps
  the copy consistent (§14.3).
- It never changes the source file (owner, 2026-12-03). It reads every
  source, finished or not, through one `SQLITE_OPEN_READ_ONLY` connection,
  never through the finished-archive read handle
  (`open_finished_read_write`) or that handle's close-time checkpoint (the
  `Drop for Archive` at fd5f378 that re-enables it). The connection sets
  `SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE` immediately after it opens, before the
  schema gate, and keeps it for its whole life, so its close never folds a
  leftover `-wal` into the file (audit finding 12). It may create `-wal`
  and `-shm` beside the source and leave them; it does not use
  `immutable=1` to avoid them except on the fallback path above.

`ST_RDONLY` is reported per mount, so a read-only bind mount or a
read-only NFS mount of a filesystem written through another mount reports
it. The `-lock` rule covers that case when `<path>-lock` exists on a local
filesystem. What stays open, where an edit through the other mount can
rewrite pages under the copy's read:

- a file with no `-lock` when the reader opens it (a copy, or one no
  dendro 0.8.0 or later writer had created or opened for writing by
  then);
- an edit by a dendro build older than 0.8.0, which takes no `-lock`
  (0.6.0 to 0.7.x edit v4 and v5 files, earlier builds v4 files; `-lock`
  arrived in 0.8.0, CHANGELOG), whether or not the `-lock` file exists;
- a network or VM-shared filesystem (NFS, SMB/CIFS, 9P, virtiofs, FUSE),
  where `flock` is not reliably shared with the writer's side;
- a reader that opens the file through another hard link than the
  writer's, since the writer's `-wal` and `-lock` are beside the name the
  writer used.

The costs:

- a reader that cannot create files in the directory of a writable
  filesystem, such as another user reading a finished archive in a
  root-owned directory, is refused and must copy the file somewhere
  writable first;
- an edit by an older build, or an in-place conversion, through another
  mount is refused while a reader on a read-only mount copies the file;
- a reader on a read-only mount that cannot open an existing `-lock`
  (another owner, mode 0600) is refused;
- a reader on a read-only mount where `flock` on an existing `-lock`
  fails (`ENOLCK` or `ENOTSUP`, as on an NFS mount with no reachable lock
  daemon) is refused, where today it reads through `immutable=1`;
- a reader that reaches a v5 file with a `-wal` through a symlink on
  read-only media is refused, where today it reads the file short;
- a reader of a rollback-mode copy whose writer was killed mid-commit
  (a hot `-journal`) is refused on any filesystem, where today it reads
  the torn file through `immutable=1`; `ArchiveMut::open` converts it in
  place, which rolls the journal back first (§14.3);
- a Windows reader of read-only media or a read-only share is refused
  (today's fallback is not limited by platform);
- `tests/read_only_media.rs` stages read-only media with `chmod` on a
  writable filesystem; those tests move to a real read-only mount (root,
  or a disk image on macOS), and the claims that a read works on a file
  or artifact you do not own and on read-only media (README, the crate
  documentation in `src/lib.rs`, and the paragraph of `Archive::open`'s
  doc comment in `src/archive/sqlite.rs` beginning "The read handle")
  gain the conditions and refusals listed here; the "Read-only media"
  paragraph of that doc comment and DESIGN.md's read-only media
  paragraph are rewritten to the rule above; and the `ReadOnly::Media`
  doc comment and its `Display` message in `src/error.rs`, which say
  `Archive::open` reads such a file, gain the same conditions.

`open_bytes` of a v4 or v5 image deserializes it into memory, where no other
writer exists, and copies it forward there (§14.3); these rules do not
apply to it.

The SQLite code that reads v4 and v5 moves behind a cargo feature, on by
default and available on wasm32, so the browser viewer converts v5 uploads.
Removing it is a separate, recorded decision, made no earlier than the
dendro release rezolus 7.0 pins.

Which audit findings still apply to v4 and v5 files in a v6 build:

- findings 1, 3, 4, 10, 11 and 14 are about v5's write path, which a v6
  build does not have;
- the writer-logic findings (5, 6, 7, 8, 9, 13) are requirements on v6's
  writer (§15);
- finding 12 does not apply to the read open above, which never
  checkpoints and adds no byte to the source;
- findings 17 and 18 change only how long a copy-forward's read takes;
- finding 2 is reachable through a copy-forward's read only in the cases
  listed above.

Every finding stays live in the older builds that write v5.

### 14.3 Copy-forward from v4 and v5

One copy, reached four ways:

| opened by | where the v6 copy goes | the v4 or v5 file afterwards |
|---|---|---|
| `Archive::open` | an unlinked temporary file in a temporary directory, read by the returned handle and gone when it drops | unchanged: no byte added; its read-only connection may create `-wal` and `-shm` beside it and leave them (§14.1) |
| `ArchiveMut::open`, `Writer::open` | in place: renamed over the file's symlink-resolved path | replaced |
| `Archive::open_bytes` | memory | the caller's buffer, unchanged |
| `rewrite::copy_forward(src, dest)` | `dest`, renamed without replacing (§9) | unchanged |

`sniff` and `sniff_bytes` still return `Sniff::Stamped { version: 4 }` or
`{ version: 5 }` for such a file, so metriken-storage's `is_archive` keeps
accepting it (§12.2).

**Why this placement (this draft).** A writing open converts in place
because its writes must land at the path the caller named. A copy beside the
input would leave the named path a v5 file that the next open converts again,
with the edits in another file. A read-only open converts privately and
adds no row to the file it reads, because a reader must not change the
archive it reads (§8.2, audit requirement 12); its SQLite read open may
create `-wal` and `-shm` beside it (§14.1). Its caller may own neither the file nor
the directory, the media may be read-only, and a build older than v6 on the
same host may still read the file. This is also how rezolus's viewers treat
a `.rez`.

**The conversion cache (this draft).** Within a process, and not on
Windows, `Archive::open` reuses a copy it made earlier when the source has
not changed since, so reopening an unchanged v4 or v5 file does not copy it
again. metriken-storage reopens an archive for each table it reads lazily
and, for a table with no kept handle, for each catalog call
(`DbHandle::Reopen` and `SegmentSource::Db` in
`metriken-storage/src/reader.rs` in the metriken repository); without a
cache each of those opens would copy the whole archive. The requirements,
which §15 case (m) tests:

- Reopening an unchanged source converts it once while its entry lives,
  for a finished or unfinished file with no sidecar and for a live one with
  a `-wal`.
  The read open's read-only connection creates `-wal` and `-shm`
  (`sqlite3WalOpen` opens `-wal` with `SQLITE_OPEN_CREATE`), and its close
  leaves them in place, for a finished source as for an unfinished one,
  because it never checkpoints (§14.2). So the key
  is observed before the source's SQLite open, and the entry is cached
  only if a second observation, made after the source's SQLite connections
  close, equals it (a `-wal` that is absent or empty counting as absent).
- A source that changed since its copy was made, by a commit or by a
  replacement at the path, misses, with three exceptions. A change within
  one timestamp tick of the filesystem that leaves every size unchanged
  can hit: a WAL commit that does not extend the `-wal`, because it
  follows a reset or overwrites frames a rolled-back transaction left,
  other than the first commit after a reset. (That commit rewrites the
  `-wal` header's salts, and a rollback-journal commit increments the
  file's change counter, both of which the key holds.) On NFS, `stat` can
  return attributes cached for up to the mount's `acregmax` (60 s by
  default). A `-wal` rewritten in place with its size and first 32 bytes
  unchanged and its mtime restored (by `touch -r`, or by `cp -p` or
  `rsync -t --inplace` onto the existing `-wal`) can hit, because a
  sidecar's `st_ctime` is not in the key. Such a hit returns what the
  path held earlier: an earlier commit, or a file since replaced.
- The key is the file's `(st_dev, st_ino)`; the size, `st_mtime` and
  `st_ctime` in nanoseconds of the file; the size and `st_mtime` of
  `<resolved>-wal` and `<resolved>-journal` (not their `st_ctime`: SQLite
  running as root calls `fchown` on each sidecar it opens, which sets it,
  so every open by root would change the key); the file's first 100
  bytes, which hold the change counter at bytes 24 to 27; the first 32
  bytes of a non-empty `-wal`,
  which hold its salts; and the directory the copy is in, so
  `Archive::open_converting_in` reuses only a copy in the directory it
  names. For the file itself, `st_ctime` cannot be set by `utimensat`, so a
  file created at a reused inode number with a copied size and mtime
  (`cp -p`, `rsync -t`) misses unless it falls within one tick of the
  original's last change.
- At most 4 copies are kept; a fifth evicts the least recently used.
  `archive::clear_conversion_cache()` evicts every entry. A copy is
  removed when its entry is evicted and no handle reads it. Each handle
  reads the copy through its own descriptor.
- Concurrent misses on one source convert once when that conversion is
  cached; otherwise each converts for itself.
- `open_bytes` and `rewrite::copy_forward` do not use the cache. A writing
  open removes the entry for the file it converts.

**What every copy-forward does:**

- **It carries** every source with its `uuid` (a `NULL` uuid gets a
  fresh one, as a copy does today), `origin`, labels, metadata, `complete`,
  anchor and heartbeat fields. A file created before the `UNIQUE` index
  `sources_by_uuid` can hold two sources with one uuid (FORMAT.md §3.1;
  dendro 0.7 and earlier could write them), which v6 refuses (§3.2
  `AddSource`, §5.2). The first source in id order keeps the uuid. Each
  later one gets a fresh uuid, and its `origin` is the repeated uuid, or
  the `origin` it already had, as `rewrite::copy_sources_into_as_copies`
  keeps a copy under a fresh uuid. So every source keeps the identity it
  had in the file (`SourceRow::identity`: its `origin` when set, else its
  `uuid`). The fresh uuid is minted at each conversion. A conversion that
  leaves the v4 or v5 file in place (`Archive::open`,
  `Archive::open_converting_in`, `Archive::open_bytes`) mints it again
  each time it converts, as for a `NULL` uuid; within one process
  `Archive::open` reuses its copy while the file is unchanged, and on
  wasm32 without `wasm-js` the sequence repeats per run (§12.4). The
  in-place conversion writes the uuid to the file, so later opens read the
  same one. It carries every segment in `seq` order with its caller
  index (v4's `caller_index` column or v5's `segment_indexes`); live WAL rows
  only, by v5's predicate, so covered rows from before 0.8.0 are left behind;
  clock observations; caller rows in `(ts, rowid)` order; bounds; documents
  in id order with their uuids.
- **It reads the source in one SQLite read transaction**, so a source that
  an older build's writer is appending to is copied as of one commit.
- **It writes the snapshot layout** (§11.2) with a new `file_uuid` and
  a new `lineage_uuid`, ending in an `Index` and `Closed`, whose `finished`
  is 1 when every source is complete.
- **It compares before the copy is used.** In the same read transaction it
  re-reads the copy and compares each source's `uuid` and `origin` with
  the ones the rules above derive from the file's and, per stream, every
  segment's `(seq, rows, first_ts, last_ts)` and bytes, the live rows, the
  caller rows and the documents with the source. A difference fails the
  open and leaves no file.

**`Archive::open` of a v4 or v5 file.**

- The source is opened by the rules of §14.2.
- The copy goes to `std::env::temp_dir()`, or to a directory the caller
  names in an open option. On Linux it is an `O_TMPFILE` file, or, where
  the filesystem refuses `O_TMPFILE` (`EOPNOTSUPP`, `EISDIR`), a named file
  as below. Elsewhere it is created with `O_CREAT | O_EXCL` as `dendro-convert-<16 hex>` and
  unlinked before the copy starts (on Windows, opened with
  `FILE_FLAG_DELETE_ON_CLOSE`). Nothing is synced. The handle reads the
  copy through its descriptor, and the copy is gone when the handle drops
  or the process dies.
- The handle is a snapshot. `refresh` finds no new record, and
  `Archive::converted_from` returns the source's schema version (4 or 5);
  it returns `None` for a v6 file. `schema_version` returns 6 on a converted
  handle. A caller following a live v5 archive that
  an older build writes reopens it to see later commits.
- **A read-only input** is copied under §14.2's rules. A temporary directory
  the caller cannot write fails the open with its I/O error.
- **A live writer on the input** (an older build): on the ordinary read path
  the copy is made from one read transaction, as of one commit. While the
  copy reads, that writer's checkpoints cannot reset its `-wal`, which grows
  for the length of the copy (audit finding 4's mechanism). On the
  `immutable=1` path, a writer holding `-lock` refuses the open (§14.2).
- **Concurrent openers** in one process share one copy through the cache
  (not on Windows); in different processes each makes its own. Nothing at the input's path
  changes.
- **An in-place conversion of the same file in progress** holds SQLite's
  exclusive lock on it, so the read open waits up to rusqlite's 5 s busy
  timeout. If the wait times out, or the SQLite open reports that the file
  is not a database (the path was renamed between the sniff and the open),
  it sniffs the path again: if the path is now v6, it opens that;
  otherwise it fails with `Error::InUse`, which is retryable. If the wait
  ends first, it reads the old file, stamped in step 6 below, whose data is
  the v6 copy's.

**`ArchiveMut::open` and `Writer::open` of a v4 or v5 file**, in place:

1. Resolve the path (`std::fs::canonicalize`). Refuse, writing nothing,
   when `statvfs` reports `ST_RDONLY` or the file cannot be opened
   `O_RDWR`, as v5's `ArchiveMut::open` refuses a read-only file today
   (`Error::ReadOnly`). Refuse also when the file has more than one link
   (another name reaches the same file: `st_nlink`, or `nNumberOfLinks`
   from `GetFileInformationByHandle` on Windows), with
   `Error::HardLinked` (a new error), which is not retryable; the check is
   repeated after steps 4 and 5 (see "Hard links" below). Each error names
   `rewrite::copy_forward` to a writable destination as the alternative.
   On Windows the `statvfs` check does not apply. A network filesystem is
   refused as §8.3 refuses a writer, with the same override.
2. Open `<resolved>-lock`, creating it with `O_CREAT` as a v5 writer does,
   and take the lock `WriterLock` takes (`src/archive/lock.rs`:
   `flock(LOCK_EX | LOCK_NB)`, `LockFileEx` on Windows); if it is held,
   refuse with `Error::InUse`. Sniff the path again: if it is now v6 (a
   concurrent opener converted it), remove `<resolved>-lock`, release the
   lock and open the v6 file (§8.1); removing it is safe for the reason step
   8 gives.
3. Remove every `<resolved>.dendro-convert-<16 hex>` whose writer lock can
   be taken: a conversion killed before its rename left it.
4. Open the source as `open_with_cache(path, _, true)` does at fd5f378, the
   open under v5's `ArchiveMut::open` without its `wrap_locked` (step 2
   holds `-lock`): read-write, `locking_mode=EXCLUSIVE`, with a 1 s busy
   timeout (`take_exclusive_lock`).
   Then `BEGIN EXCLUSIVE`, committed in step 6; `locking_mode=EXCLUSIVE`
   keeps the file lock after that commit until the close in step 8. For a
   WAL source the first read takes SQLite's exclusive lock on the file (the
   comment on
   `take_exclusive_lock`, and the test
   `a_write_handle_is_still_refused_while_a_finished_archive_is_read`); for
   a rollback-journal source, such as a `vacuum_into` copy (audit finding
   3), `BEGIN EXCLUSIVE` takes it. The open rolls back a hot `-journal` and
   reads the commits in a `-wal`. It is refused with `Error::InUse` while
   any other SQLite connection has the file open: a writer older than
   0.8.0, which takes no `-lock`, and any reader, including another
   process's `Archive::open` conversion.
5. Create `<resolved>.dendro-convert-<16 hex>` with `O_CREAT | O_EXCL`,
   mode 0600, and take the writer lock on it (§8.1). Write the copy and
   compare it. Give it the source's owner and group, then its mode bits
   (`fchown`, then `fchmod`): in that order the copy is never readable
   under the source's mode by the group it was created with, and `fchown`,
   which clears the setuid bit and a group-executable setgid bit, runs
   before `fchmod` sets them. If `fchown` is refused, fail and remove the
   file, so a conversion never changes who owns an archive; if `fchmod` is
   refused, fail and remove the file too. Sync it.
6. Stamp the source as converted. Set
   `PRAGMA user_version` to 1000 plus the source's schema version (1004 or
   1005) in the open transaction and commit it. For a WAL source, then run
   `PRAGMA wal_checkpoint(TRUNCATE)`, so the stamp is in the main file; if
   the checkpoint does not complete, fail and remove the temporary file.
   The stamped file stays at the path, and the next writing open converts
   it.
7. Rename the temporary file over `<resolved>` and sync the directory.
8. Close the SQLite connection. Remove `<resolved>-wal`, `<resolved>-shm`,
   `<resolved>-journal` and `<resolved>-lock` where they exist, then release
   the lock on `-lock`. The handle keeps the writer lock it took on the
   temporary file in step 5, which is now the archive, and continues as
   §8.1's open after its lock, so no other writer can open the file in
   between.

On Windows, step 8's close runs before step 7, because SQLite opens the
file without `FILE_SHARE_DELETE` and a rename over a file any handle holds
open fails. A rename that fails because another process holds the file
fails the conversion with `Error::InUse` and removes the temporary file;
the stamped file stays at the path.

The stamp protects an opener of an older build. dendro 0.8.x takes SQLite's
lock before `-lock` and does not check that the file it locked is still at
the path (`open_with_cache`, then `wrap_locked`). An opener that opened the
path before step 7 holds a descriptor to the old file. It waits on the
exclusive lock up to its busy timeout (1 s for `ArchiveMut::open`, 5 s for
`Writer::open`) and fails with `InUse` if step 8 has not closed by then;
otherwise it reads `user_version` 1004 or 1005,
which every build that writes v4 or v5 refuses as an unsupported schema
(each gates on `user_version` in `adopt_schema`). Without the stamp it
would adopt the old file, take a new `-lock`, and write commits that no
name reaches, reported as committed. The stamp is written before the
rename because SQLite refuses to write a file that has moved: after the
rename, the close skips its checkpoint (`databaseIsUnmoved`), so a stamp
committed into a `-wal` never reaches the main file, and a rollback-journal
write fails with `SQLITE_READONLY_DBMOVED`. A v6 build reads a SQLite file
stamped 1004 or 1005 as schema 4 or 5: `sniff` reports it so, and its data
is the source's, unchanged. Removing `-lock` in step 8 is safe here,
although `src/archive/lock.rs` never removes it: a writer that locks the old
`-lock` reaches only the stamped old file, which refuses it, or the path,
which is v6; step 1 refuses a file that another hard link names, so no
unstamped name reaches the old file. Such an opener's SQLite connection may
create `-wal` and `-shm` beside the v6 file after step 8; §8.1 removes
them.

A kill before step 6's commit leaves the source unchanged at the path, and
a temporary file that the next conversion removes in step 3. A kill between
step 6 and step 7 leaves the stamped source at the path, and the temporary
file, which step 3 removes: older builds refuse the source, and a v6 build
reads it and converts it at its next writing open. A kill
after step 7 leaves the v6 copy at the path and possibly a `-wal`, `-shm`,
`-journal` or `-lock` beside it, which belong to the old file; the next
writer's open removes them (§8.1).

- **A read-only input** is refused (step 1). So is an input in a directory
  the caller cannot write (step 5's create fails), which v5 edits in place
  today.
- **A live writer on the input** is refused: a dendro 0.8.x writer at step
  2, and an older one on a WAL file at step 4, since a WAL connection keeps
  a shared lock for its whole life. A `Writer` older than 0.8.0 on a
  rollback-journal file holds no SQLite lock between commits, so step 4
  admits the conversion; an `ArchiveMut` older than 0.8.0 sets
  `locking_mode=EXCLUSIVE` and is refused at step 4. That writer's commits wait up to its 5 s busy
  timeout during the conversion, then fail with `SQLITE_BUSY` if the
  conversion outlasts it. Its first write
  after the rename fails with
  `SQLITE_READONLY_DBMOVED`, because SQLite checks the path before it opens
  a rollback journal, so it writes no later commit; a build older than
  0.8.0 can report those ticks as `Ok` (audit finding 5).
- **Concurrent openers.** A second writing open is refused with
  `Error::InUse` at step 2 until the first releases `-lock` in step 8. After
  that it is refused by §8.1's lock while the first handle is open. Once
  that handle drops, the second's step 2 finds the path v6 and opens it. A
  reader's `Archive::open` conversion that is
  copying the file refuses the in-place conversion at step 4. A reader that
  opens the path during the conversion waits for the exclusive lock, then
  reads either the v6 file or the stamped source, whose data is the same;
  one that sniffed before the rename and opens after it finds a v6 file
  where it expected SQLite, and sniffs again (see `Archive::open` above).
- **A symlink** keeps pointing at the resolved path, which now holds the v6
  file.
- **Hard links.** A file with more than one link is refused (step 1).
  `rewrite::copy_forward` converts it to a new name, leaving every name on
  the v4 or v5 file. A link made after step 1 is caught by the same check,
  repeated after step 4 (before the copy) and after step 5 (before step
  6's stamp), by `stat` of the resolved path, since opening a descriptor
  would release the conversion's locks; the path must still name step 1's
  `(st_dev, st_ino)`. A link made between that last check and step 7's
  rename is not caught, and that name keeps the stamped v4 or v5 file. On
  Windows this build checks links at none of steps 1, 4 and 5.
- **Older builds** cannot open the file afterwards (§14.5).
- **In the same process,** a descriptor opened and closed on the source
  during steps 4 to 8 by anything other than SQLite releases the
  conversion's POSIX locks (audit finding 1's mechanism), and admits a
  writer older than 0.8.0, or another process's reader, whose commits from
  step 4 on are not in the v6 file. A SQLite connection's close does not,
  because SQLite defers it while the file is locked (`unixClose`,
  `setPendingFd`). The requirement, which §15 case (o) tests: no dendro
  open in the process opens a descriptor on a file under in-place
  conversion from step 4 to step 8, and a conversion does not reach step 4
  while a dendro descriptor on the file is open. The converter's own
  SQLite connection, opened in step 4 after it sets the flag below, does
  not consult the table. The converter closes the descriptors its step 1
  check and step 2 sniff opened on the source before it waits for the
  count to reach zero (while an `Archive::open` conversion or a
  `rewrite::copy_forward` reads the file, they stay in the entry until it
  ends). The reader holds a count of its own for its whole read, so the
  converter, which waits up to 5 s for the file's count to reach zero and
  for no other conversion's flag to be set, is refused while a reader
  reads; it keeps the `-lock` descriptor until step 8. The
  count is per open descriptor, not per call, so a converting
  `ArchiveMut::open` holds none while it waits.

  The suggested mechanism (this draft): a process-wide table keyed by
  `(st_dev, st_ino)` from `stat`, which opens no descriptor and sees one
  file through any path or bind mount. Each entry counts the dendro
  descriptors open on the file and has a flag set by a conversion. An
  opener (`sniff`, `Archive::open`, `ArchiveMut::open`, `Writer::open`,
  `rewrite::copy_forward`, step 1's `O_RDWR` check) waits while the flag
  is set, up to 5 s, then fails with `Error::InUse`; otherwise it
  increments the count before it opens and decrements it after it closes.
  A reader's refresh that reads the header of the file now at its path, to
  decide whether to follow a rebase (§12.1), counts the same way but does
  not wait: while the flag is set it stays on its file and returns no
  error, since neither the v4 or v5 file nor the copy a conversion writes
  (a new lineage, no `rebased_from`) is a file it would follow.
  A converter, after step 3, waits up to 5 s for the count to reach zero
  (then fails with `Error::InUse`), sets the flag before step 4, and clears
  it after step 8. Both checks happen under one lock: an opener checks the
  flag and increments in one step, and a converter checks for zero and
  sets the flag in one step. A large conversion takes
  longer than 5 s (criterion R5), so an in-process open of that file fails
  with `Error::InUse` while it runs.

  A reader's `Archive::open` conversion, and `rewrite::copy_forward`'s
  read, hold a POSIX lock on the source through their SQLite read
  connection, and that lock is what refuses another process's in-place
  conversion at step 4 (above). Closing any other descriptor this process
  has on the file releases it. So the entry also counts readers, from
  before the SQLite open until after the connection closes. An opener done
  with its descriptor while the file has a reader does not close it: the
  entry keeps one read-only and one read-write descriptor, each reused by
  later openers and closed under the table's lock once the last reader
  has left and no opener is using it. Two openers that open a mode's
  first descriptor at the same moment each keep theirs. A kept descriptor
  is opened, and read, without the table's lock. With no reader the
  descriptor is closed at once, and a reader that starts meanwhile waits
  for that close before its SQLite open. While a reader waits, new
  openers keep their descriptors as they would for a reader, so the wait
  ends once the openers already in flight close theirs. This
  covers `sniff`, the conversion cache's read of the file's head, step
  1's `O_RDWR` check, a reader's refresh reading the header of the
  file at its path, and the open of a file that `Archive::open` or
  `ArchiveMut::open` sniffed as v6, which the path may name no longer.
  That open reads the header through the registry's descriptor and keeps
  a descriptor only on a v6 file: a reader keeps a duplicate of it, and a
  writer opens the path again for a descriptor of its own, whose `flock`
  is not shared, and checks that one's header too. §15 cases (q) and (r)
  test it.

  Descriptors that code other than this dendro opens on the source during
  steps 4 to 8 also release the locks, and nothing in dendro can prevent
  it: the caller's own `std::fs` calls (reading the file for
  `open_bytes`, hashing it), another crate, a second, semver-incompatible
  dendro linked into the process, or a dendro open whose path is renamed
  over or retargeted (a symlink changed) between its `stat` and its open,
  so that it opens the file under conversion without having counted
  itself.

**`open_bytes` of a v4 or v5 image** deserializes it into an in-memory
SQLite database, as today, copies it forward into an in-memory v6 image,
and drops the SQLite database. Peak memory is the input buffer, the SQLite
image and the v6 image. wasm32 keeps SQLite for this.

**`rewrite::copy_forward(src, dest)`** opens `src` as `Archive::open` does
(§14.2) and writes `dest` under a temporary name in `dest`'s directory,
synced and renamed without replacing (§9). rezolus's `recording upgrade`
must use it (§14.4). It is how a caller keeps a v4 or v5 file and gets a v6
copy
that persists.

The costs of converting on open:

- the first `Archive::open` in a process of a v4 or v5 file, and every one
  after the file changes, copies the whole archive, in time and in
  temporary space about the archive's live size (Gate 2 reports the time,
  criterion R5 in the entry); except on Windows, where every open copies,
  the cache holds up to four such copies on
  disk, or in memory where the temporary directory is a tmpfs, until they
  are evicted or `clear_conversion_cache` runs;
- a writing open of a v4 or v5 file replaces it, after which dendro 0.8.x
  and every rezolus build before 6.0.0 refuse it (§14.5), systemslab's
  pinned reader included until it moves to a v6 build;
- a writing open needs a writable directory and the right to give the copy
  the file's owner;
- where the temporary directory is a tmpfs (the default `/tmp` on some
  distributions), the copy uses memory of about the archive's live size,
  and the open fails when that is not available;
- a v6 reader of a live archive that an older build writes sees a snapshot
  as of its open, or as of an earlier commit on a cache hit in the window
  described above. A follower that reopens to see new commits copies the
  whole archive on every reopen (rezolus's viewer follow mode reopens every
  `FOLLOW_INTERVAL`, `src/viewer/follow.rs` in the rezolus repository), and
  one that keeps its handle sees the writer's heartbeat never change, so
  `HeartbeatWatch` reports it stopped;
- extended attributes and ACLs on the v4 or v5 file are not carried to the
  in-place copy;
- a writing open needs free space on the archive's filesystem of about its
  live size until the rename, and takes the conversion's time (R5) before
  it returns;
- during an in-place conversion, a descriptor that non-dendro code in the
  same process opens and closes on the source releases the conversion's
  locks (above);
- a hard-linked v4 or v5 file cannot be opened for writing until the
  caller converts it with `rewrite::copy_forward` or removes the other
  names;
- a writing open that fails after step 6 (a refused rename on Windows, a
  failed checkpoint, a kill) leaves the v4 or v5 file stamped 1004 or 1005:
  v6 builds read and convert it, and older builds refuse it as an
  unsupported schema;
- the in-place copy is a new file, with a new inode and new timestamps, so a
  watch on the old file (inotify) or a check keyed on its mtime sees a
  replacement;
- on Windows a writing open of a v4 or v5 file fails with `Error::InUse`
  while any other process has it open (step 7).

### 14.4 Changes outside dendro

- A consumer that refuses a file replaced after open must not accept a
  file by its `lineage_uuid` alone, which a plain copy shares (§11.1).
  It keeps one handle and lets `Archive::refresh` follow rebases, and
  stops following when `Archive::path_refused` returns `true` (§10.6,
  §12.1). An in-place conversion (§14.3) gives the file a new
  `lineage_uuid`, and a handle on the v5 file's copy never moves:
  `path_refused` is `true` for it from the open. Opening the path again
  gives another converted handle until the conversion has replaced the
  file with a v6 one; then the consumer opens the path again to read the
  v6 file.
- metriken-storage reads lazily by path after open; it must treat
  `Error::Evicted` as retryable on any live archive (§12.3): tick records
  are punched after ordinary seals, segments after retention.
- Nothing changes in metriken-storage's `is_archive` if `sniff` returns
  `Stamped { version: 6 }` (§12.2).
- metriken-storage's `RezDb::is_dendro` and `refuse_dendro`
  (`rez/rez_sqlite.rs`) compare SQLite's `application_id` with
  `dendro::archive::APPLICATION_ID`. On a v6 file SQLite fails with "not a
  database", so `is_dendro` returns `Err`. They must call `sniff` first.
  dendro keeps `APPLICATION_ID` exported while it reads v5.
- metriken-storage should keep one `Archive` per opened recording and share
  it across tables when `Archive::converted_from()` is `Some`, as `SharedDb`
  does for bytes. dendro's conversion cache (§14.3; not on Windows) keeps a
  reopen of an unchanged v5 file from copying it again, but each reopen still checks the
  stamp and opens a descriptor.
- rezolus's `recording annotate` opens the recording with
  `ArchiveMut::open`, so annotating a v4 or v5 recording converts it in
  place (§14.3). A rezolus viewer that opens a live v5 recording written by
  rezolus 5.x sees it as of the open (§14.3).
- rezolus's `upgrade_dendro` (`src/parquet_tools/mod.rs`, behind `recording
  upgrade`) chooses its path from `Archive::open(path)` and
  `schema_version()`, then reindexes the file in place. Under a v6 build that
  open copies the whole archive and reports 6. It must call `sniff` to learn
  the schema version, and call `rewrite::copy_forward` to write a v6 copy.

### 14.5 What older builds do with a v6 file

dendro 0.8.x and earlier read the first bytes as not SQLite and refuse the
file as `NotAnArchive` ("not a SQLite database"), not as an unsupported
schema version. That message cannot change in released builds. A last 0.8.x
patch release could recognise the v6 magic in `sniff` and refuse it as
"schema 6, needs a newer dendro"; recommended, not required. This applies
to every file a v6 build has converted in place (§14.3), so a person who
still reads a recording with an older build copies it first, or converts it
with `rewrite::copy_forward` (`recording upgrade`) to a new name. A v4 or v5
file left
stamped 1004 or 1005 by a conversion that failed after its stamp (§14.3) is
refused by older builds as an unsupported schema version.

### 14.6 Changing v6 without a new version

These changes keep `format_version` 6, and a 6.0 reader reads the result:

- a new record kind, operation or index section whose high bit is clear: an
  older reader skips it, which must leave it reading correctly, as a nullable
  column does today;
- a new field after the existing fields of an operation or section, under
  the same condition;
- a new reserved metadata key, or a new document kind.

A file that holds a new kind, operation, section or field is not written by
an older build (§2.3): it would drop what it skipped. A new metadata key or
document kind does not stop an older writer; it carries them as strings.

A change an older reader would misread uses a high-bit code, or a new head
`flags` bit that does not change framing: the older reader refuses it by
name instead of misreading it. A `flags` bit is refused only on a record
the reader decodes (§2.2: open decodes the header, the newest index, the
records after it and the records its `LiveRecords` lists). A change to
records open does not decode, such as a commit holding segment blobs that
a later read reaches by offset, also needs a high-bit index section, so
that open refuses the archive. Anything else, a change to framing or to an
existing field's meaning, is version 7, and ships as v6 did (§14): a
reader for the previous version and a copy-forward, unless it is made
under a reserved header field, below.

A later change that sets no reserved header bit (below) may not add a
record of exactly 64 bytes that can follow a `Commit` with operations,
whatever its kind. §2.4's lost-marker rule reads
past a 64-byte span that does not check after such a commit, because only a
sync marker, which changes no state, can fill it; a damaged record of the
new kind there would be read past and its state lost without an error.

One case of this is named because a flag could otherwise express it: a head
flag, or any other change, that alters how an `Index` record's section
framing (`section_count` and each section's `code` and `len`) or its
`Archive` section is laid out is version 7, unless it is made under a
reserved header bit (below), which a 6.0 reader refuses before it reads
any index. Open finds and decodes the
`Archive` section of an index it cannot otherwise decode by the 6.0 layout,
whatever the head flags (§4.2 step 3), and a different layout there would
make it set this file's newest index aside as bytes inside a blob.

**Reserved header fields (owner, 2026-12-17).** The header record has
four fields a 6.0 writer writes as zero, at fixed file offsets:

| file bytes | field |
|---|---|
| 13 | the head's `flags` (§2.2) |
| 14 and 15 | the head's `reserved` `u16` |
| 36 to 39 | the head's `reserved` `u32` |
| 50 and 51 | the meta's `reserved` `u16`, after `format_version` (§2.3) |

A reader never ignores a non-zero value in any of them. Every v6 reader,
from dendro 0.9.0-alpha.1 on, refuses such a file at open step 1 (§4.2),
after checking `format_version` and before it reads any byte after the
header record, with `Error::UnsupportedFeature`. A writing handle refuses
it the same way. A `refresh` that would follow such a file, such as a
rebase's file at its path, does not move to it: the handle keeps reading
its own file, as for any file that is not its successor (§12.1). `sniff`
reads only `format_version` and still reports version 6.

The meta's `reserved` field is a set of 16 feature bits. A later 6.x
revision of this document may define one, from bit 0 up, and a writer that
implements the revision sets the bit in every file whose content depends on
it. Under a bit, everything after the header record may change, framing
included: the shape and placement of records, the layout of the file after
the header (fixed regions inside one file, say), the meaning of an
existing field, and how open finds the end of the log. What must not
change is what a 6.0 reader reads to reach the refusal: the magic, and a
header record at offset 8 that is valid by §2.2 with `kind` 1 and
`number` 0, holding `format_version` and this field at their offsets.
Fields after `created_by` may still be added (above). A reader that
implements every bit set reads the file; a reader that finds a bit it
does not implement refuses it as above, never reads it as damage or as
the end of the log.

A bit is set only in the header of a new physical file (a create, a
rebase's file, a snapshot, a conversion's copy), never added to the header
of an existing file. The header record is written once (§2.3), and a
reader that holds a file does not read its header again before it reads
forward: its refresh reads the records after its view (§12.1), and
re-reads the header only when it reopens. Records in a new layout would be
read by 6.0 rules before that reopen, so a bit added to an existing file
could be read as 6.0 records rather than refused. A rebase's file is a
new file, so a writer that implements a bit may move a 6.0 file to it by a
rebase; a reader holding the old file then refuses to follow and keeps its
last consistent view, which is stale but never wrong. A writer that opens
a file without the bit writes it by the rules of the bits that file's
header sets. A layout under a bit is therefore 6.x, not version 7, and
needs no copy-forward: a reader that implements it reads 6.0 files as
well.

The head's `flags` and `reserved` fields keep §2.2's rule on every record,
the header included: a bit there may not change framing. A change that
does uses a bit of the meta field.

## 15. Audit requirements, and where this draft meets them

Each needs a test in the v6 implementation that fails when it is broken. For
findings 1 to 10, 13 and 14, the entry's Gate 1 names the test, the mutation
that turns it red and where it runs; the tests below are its source.

| audit finding | section | the test |
|---|---|---|
| 1, refused open deletes a live `-wal` | §8.1 | a writer in a child process; the parent opens and closes the archive with `std::fs` and `sniff`, then attempts a second writer, which is refused; kill the child; every committed tick reads back |
| 2, `immutable=1` reads pages rewritten under it | §2.2, §4.4, §8.2, §14.2, §14.3 | A v6 build has no v5 writer, so every case that needs a live or killed v5 writer runs a helper built against dendro 0.8.3, a release that writes v5, outside the workspace (as the storage probes are). (a) Mutate one byte of a live segment, of an index and of a tick record; each read fails by CRC, and a truncated last record reads as the end of the log. (b) A reader holds a view of a finished v6 archive while a writer in another process opens it, appends, punches and rebases; every read returns the view's answer, `Evicted` or `Corrupt`, and no other bytes. The writer evicts segments the view lists and writes an `Index`, so §10.3 punches them; the test asserts that at least one read returns `Evicted`. Removing the blob CRC check, so a punched range reads as zeros, turns (b) red. (c) `ArchiveMut::open` of a v5 archive whose `-lock` the helper's `Writer` in another process holds is refused with `Error::InUse` before any SQLite open (a test-support counter of SQLite opens reads zero), and the file's bytes, its mtime and the directory listing are unchanged. Not taking `-lock` in §14.3 step 2 turns (c) red: the refusal then comes from the SQLite open of step 4. (d) A finished v5 archive with an existing `<path>-lock`, in a directory the reader cannot write (`chmod 0555`) on a writable filesystem, run as an unprivileged user (as root `ReadOnlyDir::new` returns `None` and the case is skipped): `Archive::open` and `rewrite::copy_forward` both refuse it at the SQLite open. Restoring today's fallback turns (d) red. (e) The same directory through a read-only bind mount on Linux (`mount --bind -o ro`, as root or unprivileged under `unshare --user --map-root-user --mount`): both open it with `immutable=1`. While an `Archive::open` conversion is reading the source (a test-support hook pauses it after its first segment), the helper's `ArchiveMut::open` and a v6 in-place conversion through the original writable path are both refused with `Error::InUse`. The same through a symlink in another directory pointing into the read-only mount, so `<link>-lock` does not exist. Dropping the shared lock on the fallback path, or releasing it before the copy-forward finishes reading, turns (e) red; looking up `-lock` beside the path as given turns the symlink half of (e) red. On macOS, a read-only disk image: both open it with `immutable=1`. (f) On a read-only mount, `Archive::open` and `rewrite::copy_forward` both refuse, with SQLite's error (`CannotOpen` or `ReadOnly`): a v5 archive with a `-wal` and no `-shm`, left by the helper's writer killed with SIGKILL (today's `a_wal_sidecar_without_shm_is_refused_rather_than_read_short`), opened directly; the same through a symlink in another directory, so `<link>-wal` does not exist; and a copy made by the helper's `vacuum_into`, left with a hot `-journal`: a rusqlite connection in a child process sets `PRAGMA cache_size=1` and `PRAGMA cache_spill=1`, rewrites rows inside `BEGIN IMMEDIATE` until `sqlite3_db_status(SQLITE_DBSTATUS_CACHE_SPILL)` is above zero, signals the parent, and is killed before `COMMIT`; the test asserts the `-journal` begins with the journal magic `d9 d5 05 f9 20 a1 63 d7`. Dropping the `-wal` check turns the direct case red; checking sidecars beside the path as given turns the symlink case red; dropping the `-journal` check turns the `-journal` case red. (g) `Archive::open` of a v5 archive the helper's `Writer` holds in another process (as in `tests/writer_lock_process.rs`, with `append-until-killed` from 0.8.3 holding the writer) succeeds, and returns the archive as of one commit: every row it returns was committed, and per stream the rows are a prefix of what the writer committed. Taking the shared lock on every open turns (g) red. (h) The hot-`-journal` copy of (f) on a writable filesystem: `Archive::open` refuses it with SQLite's error, and `ArchiveMut::open`, run after it, converts it in place: the `-journal` is gone, the path holds a v6 file, and its rows read back as they were before the child's transaction. Restoring today's fallback turns the `Archive::open` half of (h) red. |
| 3, copies not in WAL mode | §11.2 | a snapshot and a `serialize` image accept a writer and a concurrent reader |
| 4, `-wal` high-water size | §10 | no file other than `<path>` exists in the directory during a write, a crash and a reopen |
| 5, dropped ticks reported as `Ok` | §7 | a failing disk (a full RAM disk, as the audit used, and persistent `EIO` from the fault shim of the entry's Gate 1): `dropped_ticks` equals the ticks not in the file; a non-tick commit does not reset the consecutive count. `writer_policy::a_sync_after_a_dropped_tick_is_an_error_and_the_writer_goes_on`: the next `sync` returns `Error::DroppedTicks`, and the writer goes on |
| 6, caller closure panic kills the writer silently | writer | a panicking `StreamFilter` becomes the writer's reported error |
| 7, a stream twice in a seal batch | §6 | a batch naming a stream twice seals it once |
| 8, add and resume are several commits | §6 | SIGKILL at every write and sync during add and resume (the fault shim of the entry's Gate 1); the archive holds all of it or none |
| 9, a failing seal is never surfaced | writer | deferred seals are counted per stream |
| 10, kill during create | §9 | SIGKILL at every write, sync and rename of create, and at the directory sync (the fault shim of the entry's Gate 1); the name holds a valid archive or nothing, and a later `create` of the name succeeds |
| 11, no `fullfsync` on macOS | §7 | the sync call per commit is `F_BARRIERFSYNC` and at close `F_FULLFSYNC` (checked by a syscall trace) |
| 12, close-time side effects | §8.1, §14.2 | open and drop a reader and a refused writer of a v6 file; the file's bytes and mtime are unchanged. The copy-forward's read open never checkpoints (§14.2): conversion case (p) |
| 13, tick fallback loses atomicity | §6 | a tick naming an unknown source writes nothing and names the source |
| 14, `seq` wraps through `as i64` | §3.1 | `seq = u64::MAX` round-trips; a `source_id` above `u32::MAX` from the API is refused |
| 15, leading run deleted uncounted | §3.2 | rows 1–5 with the anchor at 3: segment `[3, 5]`, `dropped_leading` 2 |
| 16, `clock_offsets` holds caller pairs | §3.2 | documented; no test |
| 17, retention reads one page per segment | §10.3 | retention reads no body: count `pread`s into bodies during an eviction (zero) |
| 18, catalog reads not index-only | §4 | after open, `read::catalog` reads no body (zero `pread`s into bodies); open itself reads only the final record's blobs (§2.4) |
| conversion on open (not an audit finding) | §14.3 | (i) `Archive::open` of a finished v5 archive with no sidecar leaves the file's bytes and its mtime unchanged, and the directory listing unchanged except for the `-wal` and `-shm` its read-only connection may create (§14.1), returns the same rows as the 0.8.3 helper reads, and leaves nothing in the temporary directory once the handle drops. The same for a finished archive whose `-wal` still holds commits, and for an unfinished one, except that the read open may leave `-wal` and `-shm` beside it (§14.1): the rows the helper reads afterwards are unchanged. Writing the copy beside the input turns (i) red. (j) Two processes call `ArchiveMut::open` on one v5 archive, with a test-support hook that pauses the second after its first sniff until the first has returned its handle and dropped it: the second then opens the v6 file, and no `-wal`, `-shm`, `-lock` or `.dendro-convert-*` file remains. Also run 100 times with no hook: each time exactly one converts and the other is refused with `Error::InUse` or opens the v6 file. Dropping step 2's second sniff turns the hooked case red: the second opener reaches the SQLite open with a v6 file. (k) SIGKILL at every write, sync, truncate and rename of an in-place conversion (the fault shim of the entry's Gate 1): after each kill the path holds either the v5 archive (stamped 1004 or 1005 after step 6) with every committed row, read by the v6 build, or the v6 copy with the same rows, and the next `ArchiveMut::open` succeeds and leaves only the archive. The in-process fault hook reaches the copy's writes, syncs and truncates, the rename and the directory sync, as a crash or a single failure; SQLite's writes in step 6 (the stamp and its checkpoint) need the shim. Renaming the copy over the path before copying into it, with the link re-check after step 5 removed (it otherwise refuses the replaced path before any fault), turns (k) red: a crash during the copy leaves a path that holds neither archive. (Writing the copy over the source itself corrupts the source with no fault at all, so it cannot be the mutation.) (l) The conversion paused by a test-support hook after step 4; the 0.8.3 helper starts `Writer::open` of the path, which waits on SQLite's lock; the conversion resumes within the helper's 5 s busy timeout. The helper's open fails with an unsupported schema version, and the v6 file holds no row from it. Skipping step 6's stamp turns (l) red: the helper opens the replaced file, its ticks are acknowledged, and none is in the v6 file. (m) The conversion cache: two `Archive::open` calls in one process on an unchanged v5 file convert once (a test-support conversion counter reads 1), and both handles return the same rows, for a finished file with no sidecar, for an unfinished file with no sidecar, and for a file the helper holds live with a `-wal` (a helper holding no live `SourceWriter`, already checkpointed, so that nothing commits between the two opens: 0.8.3 bumps heartbeats every 5 s only for sources with a live `SourceWriter`, and checkpoints every 10 s); after the 0.8.3 helper resumes the source with `resume_source` and commits one more tick, the next `Archive::open` converts again and returns that tick; five distinct files evict the first entry, and its temporary copy is gone once its last handle drops. Leaving the `-wal`'s stamp (size and mtime) and its first 32 bytes out of the key turns (m) red: the reopen after the helper's commit returns the old copy without the tick. Leaving out the stamp alone does not, because the helper's commit after `resume_source` changes the `-wal`'s salts. Treating a created empty `-wal` as a change turns the unfinished half red: the read-only connection leaves a 0-byte `-wal`, and the counter reads 2. (n) A v5 file with a second hard link: `ArchiveMut::open` is refused with `Error::HardLinked`, and both names still hold the unchanged v5 file. Removing step 1's link check turns (n) red. (o) An in-place conversion paused by a test-support hook after step 4; another thread of the same process calls `sniff` and `Archive::open` on the path, and each waits and then fails with `Error::InUse` or returns after the conversion; while the conversion is still paused, a child process's SQLite open of the source is refused. Letting `sniff` bypass the registry turns (o) red: its close releases the conversion's lock and the child's open succeeds. (p) A finished v5 file whose `-wal` holds commits, opened and dropped by `Archive::open` and by `rewrite::copy_forward`, leaves the file and its `-wal` byte-for-byte unchanged. Reading the source through a read-write connection whose close checkpoints, as fd5f378's `open_finished_read_write` and its `Drop` did, turns (p) red. Clearing the flag on the read-only connection alone does not, because a read-only connection cannot checkpoint; the flag is kept so that a change to the open's flags cannot bring the fold back. (q) An `Archive::open` conversion paused after its first segment; in the same process a `sniff`, a second `Archive::open` and an `ArchiveMut::open` of the path, then another process's `ArchiveMut::open`, which is refused with `Error::InUse`, and the file is unchanged. Closing the descriptor of any of the three at once, or not counting the paused conversion as a reader, turns (q) red: the other process converts the file under the reader. The same for `rewrite::copy_forward` paused after its first segment, with a `sniff` and an `ArchiveMut::open`; not counting its read as a reader turns that half red. Also 1000 `sniff`s and two refused `ArchiveMut::open`s during the pause leave at most two more descriptors open, and afterwards 1000 conversion-cache hits on another file leave none; keeping every descriptor until no open of the file is counted turns that red. (r) A v6 reader whose path comes to name a v5 file that another thread's `Archive::open` conversion is reading refreshes; another process's `ArchiveMut::open` is still refused with `Error::InUse` (`tests/follow_onto_v5.rs`). Reading the header with a descriptor of the refresh's own turns (r) red: the other process converts the file. During a paused in-place conversion of the path, three refreshes and a read return within 2 s and the reader stays on its file; passing the registry's 5 s wait to the refresh turns that red. An `Archive::open` and an `ArchiveMut::open` that sniff the path as v6 and are paused by a test-support hook before they open it, while a v5 file is renamed over the path and another thread's `Archive::open` conversion reads it, fail; another process's `ArchiveMut::open` is still refused with `Error::InUse`. Opening the file outside the registry in either turns that red. |
