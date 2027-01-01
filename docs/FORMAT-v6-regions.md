# v6 as fixed regions inside one file (draft)

Status: a draft for the owner, not adopted and not implemented. It states
the sections of [FORMAT-v6.md](FORMAT-v6.md) that change when every v6 file
is divided into fixed regions, and points to FORMAT-v6 for the rest. On
adoption its text replaces the sections named in §R1, and this file is
removed. The measurements and the reasoning are in [the regions journal
entry](journal/2026-12-17-regions-in-one-file.md), whose "Owner's choices"
table this draft follows; a block marked **Choice N** names the choice of
that table it depends on, with the recommendation taken here, or the
owner's decision where one has been made. A second review changed it;
the entry's "Changes since round 1" lists each change by section. Round 4
adds `Index` parts (§R3.1, choice 11, decided) and answers the TLA+
model's findings; the entry's "Changes in round 4" lists each change.
Round 5 makes region headers ABA-proof: a freed region's header block
holds a tombstone with a fresh `seq` (§R2.7), so a position's header
only ever increases, and the refresh's probe is re-derived on that
(§R8.2); the entry's "Changes in round 5" lists each change. Round 6
states that a read of a header block is not assumed atomic against a
write of it (§R2.8), and makes the open's comparison and the refresh's
probe safe against a read that returns a mix of two values. It also
makes the probe find a view whose head or change in progress was
dropped and its `seq` issued again (§R8.2); the entry's "Changes in
round 6" lists each change. Round 7 answers the TLA+ model's round 3:
the refresh reads a change in progress's header again after its `Index`,
and a view holds a bound for a head that failed (§R8.1, §R8.2); the
entry's "Changes in round 7" lists each change. Round 8 retries a change
whose header synced from its `Index`, and a writer open completes a
change in progress at another position. Round 9 retries a failed header
write or sync at another position too, and holds the position it leaves
until the change completes (§R6.3, the owner's choice 13); the entry's
"Changes in round 8" and "Changes in round 9" list each change.

Section numbers `§R` are this file's. "§N" alone is FORMAT-v6's.

This draft borrows from a ring-mode draft of 2026-12-11 (not merged): the
region header in a block of its own, the seeded record check, `prev_seq`
and `prev_end`, the open's search of a change in progress, and the
refresh's check of the writer's next region. It differs from that draft
in that retention is by catalog operations as today (`evict_before`), not
by reuse of the oldest slot; free regions are punched, all but a
tombstone in their header block (§R2.7); mostly dead regions
are cleaned; and there is no byte cap, so no seal is ever forced by one.

## R1. What changes

| FORMAT-v6 | under regions |
|---|---|
| §1, §3, §5, §6 | unchanged, except that every record offset becomes `(seq, offset)` (§R3) and the operations of §R7.8 are added |
| §2.1 `ref` | gains the region's `seq` (§R3) |
| §2.2 framing | unchanged except the seed of `meta_crc` (§R2.3) |
| §2.3 kinds, `Header` | kinds 6 `Region` and 7 `Blobs` added; `Header` gains `region_bytes`; `Superseded` (5) is no longer written; `rebased_from` and `generation` stay in the layout, always absent and 0 |
| §2.4 | replaced by §R2.4 to §R2.6 |
| §4.1 | `Regions` and `Parts` sections added; `Segments` and a source's `metadata` hold only what no part holds (§R3.1); `Archive.index_offset` becomes `(seq, offset)` (§R3) |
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

**Choice 2 (decided 2026-12-18).** `region_bytes` is chosen per file at
create, stored here, and never changed; the default is 8 MiB. A caller
that writes a linear recording (`rezolus record`) creates it with 16 MiB:
its `Index` is then a smaller share of what it appends, and a refresh
reads half as many headers (§R8.2). A file's regions are all one size.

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
  with an error (`Error::Message`, naming the length that does not fit
  and the region size), and nothing of it is written. A refused `Index`
  leaves a region change owed, so later commits are refused too while it
  does not fit; a commit can also be refused after the region change
  made for it. The `Writer` splits a seal batch and a too-large segment
  (§R6.2).
- an `Index` is kept small by parts (§R3.1): the writer moves `Segments`
  entries and source metadata out of it into parts before it would
  exceed T, the lesser of a quarter of a region and 2 MiB. A reader
  refuses a part whose body is longer than half a region as damage
  (`Corrupt`); a writer keeps the whole `Blobs` record within half a
  region. So an `AddSource` (or a `PatchMetadata` or
  `SetIdentity`) is refused with that error only when one source's
  metadata alone exceeds half an empty region: 4 MiB less a header at
  8 MiB. An `Index` that is still larger than half a region after every
  movable entry has moved (its other sections, §R3.1 "What does not
  move") is refused the same way.

Records spanning regions are left for a later 6.x bit if a caller needs a
blob above 1 GiB less a header.

**Choice 11 (decided 2026-12-18): `Index` parts, named by reference.**
Without parts, the `Index` grows 72 bytes per live segment, and a head
region must hold it, so a file that keeps its segments could no longer
be written once its `Index` filled a region: for one source like the
journal entry's recording, about 3.3 days at 8 MiB and 7 days at 16 MiB,
and hours with five sources. Parts (§R3.1) remove that limit: the `Index`
stays at most T, and older entries live in immutable parts in cold
regions. Choice 1 (one layout for every file) stands with it.

### R2.2 Regions and the region header

A region starts with a region header: a record framed as §2.2, kind
`Region` (6), `number` 0, `index_offset` 0, no body, unseeded `meta_crc`
(as §2.2 computes it), followed by zeros to the region's first 4,096
bytes. Meta:

```
u64    seq             this use's sequence number, at least 1; one counter for the whole file, shared with tombstones (§R2.7)
u64    nonce           random, chosen afresh at every write of a region header, a retry included
u32    position        p; must equal (offset - 4096) / region_bytes
fileid file_uuid       must equal the header's
u8     role            0 head, 1 cold, 2 tombstone (§R2.7)
u64    head_seq        the highest seq of any head region header the writer had written when it wrote this one; a head header's own seq
-- head regions only --
u64    prev_seq        the seq of the base head region (§R6.3): the last head region whose Index sync returned; 0 for the first
u64    prev_end        offset within the file where the base region's log ends: the end of its last commit or Index whose sync returned, never past a marker (§R2.4, §R6.3); 0 for the first
u8     prev_abandoned  1 when the writer left the base region after a failed write or sync, or after an unclean end (§R6.4)
u64    first_number    the number of the Index that follows this header
```

A region header that is a tombstone (`role` 2), does not check, names
another `file_uuid` or position, or is all zeros makes the region
*free*: no reader takes anything from it. A region's header has a block
of its own, so a torn record write cannot damage it, and the region's
records start block-aligned. The writer never punches that block
(§R7.3).

A header that checks with a `role` above 2 was written by a later 6.x
layout. A reader does not take it as free, since that could misread the
region. It refuses the archive with `UnsupportedFeature`, naming the
role, at the open (§R5 step 2) or the refresh (§R8.2 step 3) that reads
it. A writer refuses it as well. This is §14.6's rule for a high-bit
code, applied to the field.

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
header write on a retry can cause: the next writer may issue the torn
header's `seq` again, at that position or another (§R12).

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
- A synced view's cut (§R8.1) ends a log at the start of the commit it
  leaves out, or at a lost marker just before it.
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

A cold region holds copies of segment blobs that cleaning moved (§R7.4)
and `Index` parts (§R3.1), in records of kind `Blobs` (7), seeded as
§R2.3, `number` 0 and `index_offset` 0 (they are not part of the log).
Meta: `u32 count`, then `count` blobs (§2.1). A `Blobs` record has no
operations; the blobs in it are named by a `MoveBlobs` operation in the
head (§R7.8), or, for a part, by an `Index`'s `Parts` section, as
`(seq, offset, len, crc)`. A part is a `Blobs` record of its own, with
`count` 1. A cold region is never the newest head and has no `Index`.

### R2.7 Tombstones and monotone headers

Freeing a region (§R7.3) overwrites its header block with a
*tombstone*: a record framed as a region header (kind `Region`, `number`
0, `index_offset` 0, no body, unseeded `meta_crc`, zeros to 4,096 bytes)
with `role` 2 and no head-only fields. Its `seq` is the next of the
file's one counter (§R8.3), so it is above every header and tombstone
written before it; its `nonce` is fresh; `position` and `file_uuid` are
the region's; `head_seq` is as for any header. No record is ever
written under a tombstone, and nothing is seeded by it.

A reader treats a tombstone as a free region, as it treats a header
that does not check, with two differences. Its `seq` counts toward the
next `seq` (§R8.3) and toward `high_seq` (§R3). And its `(seq, nonce,
role, head_seq)` is a value in the header vector (§R5 step 2), compared
like a header's.

**Why a tombstone's `seq` counts toward the next `seq`.** If it did not,
a writer could issue a head the `seq` of a tombstone already in the file.
§R8.2 step 4's second bullet opens a view again when the probe finds `v`
with another nonce, so every refresh of a view on that head would open
again for as long as the tombstone stays. That costs reopens, not
correctness: every comparison that decides correctness uses the nonce
too, and the TLA+ model of this layout (its own PR) found no
counterexample when the next `seq` leaves tombstones out (its
`MutSeqNoTomb`, stopped at depth 33). Counting them also keeps "a
position's value only increases", below, true of `seq`s as well as of
values. The model does not show the rule is needed.

**Why `head_seq` rather than a tombstone's own `seq`.** A refresh must
count a tombstone in its comparison: without that, the model's hand trace
and its lag shape fail (`reg_tomb_f1_nohs`, `reg_tomb_lag_nohs`, its
`MutNoHeadSeq`). Opening again on any value whose `seq` is above `h`
would be as safe, since every write after the view's vector was read has
a `seq` above `h`. What `head_seq` buys is fewer reopens: a cold
region's header and a tombstone written while the head stays put carry
`head_seq` `v`, and do not open a view on `v` again, while their own
`seq`s would. A cleaning pass opens a cold region with no head change,
and frees with no head change a region that no `Index` in the base's
log names (§R7.2's `Index` hold; most victims wait for the next region
change), so under the `seq` rule each refresh that overlaps cleaning or
retention's frees would open again. This is a claim about
cost; the reopen rate under either rule is not measured.

What it buys: **a position's durable header only ever increases.** Every
write to a header block, a header of a new use or a tombstone, carries a
`seq` above every one written before it, and nothing else writes or
punches that block. Without a power loss, a position's durable value
therefore never returns to an earlier one. With the block punched, as
before round 5, a position went header, zeros, header, zeros, and two
reads of zeros could bracket a whole use of the region: the ABA case by
which a writer that moves during a refresh's probe hides from it (the
journal entry's "Round 5").

What a read returns can still go back, in three ways:

- **A dropped page.** An unsynced write's page is dropped after a failed
  sync and then evicted, and the read returns the durable value again.
  §R8.2 says why the probe does not depend on it.
- **A power loss.** A power loss can tear a header or tombstone write.
  The block then does not check, so the position reads as free after it
  has held a header. A torn retried header can also let its `seq` be
  issued again, with a new nonce (§R8.3, §R12). No view outlives a power
  loss, since the page cache it read from is gone. A view opened after
  one records the torn block's bytes (§R5 step 2). Round 5 said a
  position never returns to zeros, or to a block that does not check,
  once it has held a header. That is false after a power loss, and
  harmless to live views for these reasons.
- **A mixed read.** A read that overlaps a write of the block, on a
  filesystem where the two are not atomic against each other, can
  return a mix of the two values (§R2.8).

`head_seq` lets one read of a position show that a head region newer
than a reader's was written, even after that head's own position has
been freed and reused. Every header and tombstone written after a head
header whose sync returned carries that head's `seq` or a higher one. A
writer opening a file starts from the highest `head_seq` in the header
vector it read (§R5 step 2). The newest head region is in that vector,
since a head region is freed only after a later one exists, and a
synced head's position holds it or a later value. A head header whose
sync failed is not covered. If its page is dropped and evicted before
the next writer's open reads its position, that writer can issue its
`seq` again, and write headers whose `head_seq` is below it (§R8.3).
§R8.2 says how a view that took such a header finds out.

### R2.8 Reading a header block

**Read atomicity is not assumed.** This draft does not assume that a
read of a header block is atomic against a write of it. Here is how
each filesystem behaves for the buffered reads and writes the library
uses:

- **XFS:** a buffered read takes the inode's I/O lock shared, and a
  buffered write takes it exclusive. A read returns the block as it was
  before a write or after it, never a mix. In Linux 6.x,
  `xfs_file_buffered_read` (fs/xfs/xfs_file.c) takes
  `XFS_IOLOCK_SHARED` and `xfs_file_buffered_write` takes
  `XFS_IOLOCK_EXCL`.
- **ext4:** a buffered read takes no lock against a buffered write of
  the same page. It copies the page while the write may be copying into
  it, so a 4 KiB read can return the start of one value and the rest of
  another. In Linux 6.x, `ext4_file_read_iter` reaches `filemap_read`
  (mm/filemap.c), which copies a folio that is up to date without the
  inode lock or the folio lock. `ext4_buffered_write_iter` takes the
  inode lock, which no buffered read takes, and `generic_perform_write`
  copies into the folio under the folio lock, which `filemap_read` does
  not take for an up-to-date folio.
- **APFS:** not documented, and its source is not public, so it is
  treated as ext4.

These statements come from reading the kernel source, not from a
measurement: no test here has produced a mixed read on ext4 or shown
that XFS never returns one.

A reader could find out which filesystem it is on, but the rules below
cost little and hold on all three. A *mixed read* is a mix of two values
of one block: the block as it was before a write, and the value the
write puts there. Three facts bound what a mixed read can do.

- **In a live file, a block that does not check is either recorded or
  mixed.** Every write to a header block is a whole header or tombstone
  that checks (§R2.2, §R2.7). A block that does not check otherwise
  holds bytes from before any such write: zeros, at a position the file
  holds whose header was never written (growth, §R7.3), or a write torn
  by a power loss. No view outlives a power loss. The vector of the open
  or refresh that made the view records the bytes of each block that
  does not check (§R5 step 2). For a position beyond the vector's length
  the recorded bytes are zeros, since the file is extended with zeros
  and never truncated (§R6.4), and a header block that a power loss left
  at a position the file holds only in part is zeroed by the next writer
  open before any growth makes the file hold that position whole (§R6.4,
  "A position held in part").

  So a read that does not check and differs from the recorded bytes
  overlapped a write. A mix differs from the block as it was before the
  write in at least one byte the write changed. When the block before
  the write was the recorded bytes, the mix therefore differs from them.
  When a header was written there since, the mix equals the recorded
  bytes only if the bytes it takes from two headers, each with a nonce
  chosen afresh, match bytes recorded before either was written: a
  chance of about 2^-64.
- **A mix that checks is a chance of 2^-32 per mixed read.** Its
  `meta_crc` would have to match bytes taken from two writes. The draft
  accepts it as it accepts a stale frame that checks (§R2.3).
- **While a header or tombstone write is in progress, the writer writes
  nothing else to the file.** The `Writer` is one thread (DESIGN.md: "the
  writer is a single thread") and issues one write at a time. An
  `ArchiveMut` gets the same property another way: every write goes
  through a method that takes `&mut self` (a `transaction` only stages
  operations, in a `Transaction` that is not `Sync`, and writes after
  its closure returns), and `ArchiveMut` itself is not `Sync`, since
  the `Archive` it holds keeps its state in a `RefCell`, so no two threads can call it at
  once. One handle issues one write at a time, and the file's lock
  admits one writing handle. A punch
  does not touch a header block (§R7.3). So two reads of one block that
  return the same mix were made during the same write, and nothing else
  in the file changed between them. Two mixes of different writes are
  equal only by the chance above.

A header block is written only to a region that is not in use: a new
use's header, before any record of that use (§R6.3), or a tombstone,
after the commits that free the region are durable (§R7.3). No header
is written over a header of its own change (§R6.3's retry): a change
whose header was synced is retried from its `Index`, a change whose
header's write or sync failed is retried at another position, holding
the first, and a writer open completes a change in progress at another
position (§R6.4 step 1). Round 7 wrote over the change's header in every
retry, and round 8 still did after a failed header sync. A header whose
own sync failed can be made durable by a later sync, so both wrote over
a header that could be on disk (the journal entry's "Changes in round 8"
and "Changes in round 9"). Reading a block mid-write as free is
therefore right about the region's use at that instant. What a mix loses is the earlier value: its `seq`, and its
`head_seq` as evidence that the writer has moved. Two places depend on
that evidence, and each compares a block that does not check with the
recorded bytes:

- the open's comparison of two header vectors (§R5 step 6);
- the refresh's probe (§R8.2 step 3), which reads such a block again.

Round 5 took every block that does not check as one value, "does not
check". So two mixed reads compared equal, and a mixed read lost the
evidence of a head change (the journal entry's "Round 6").

Every other read of a header takes a mixed read as a header that
changed or that does not check: §R5 step 4's re-read, §R8.2 step 1 and
§R8.3. Each then restarts the open, opens again or returns `Evicted`.
That is conservative, and it is the answer the write gives once it
completes. A writer's open holds the lock, so no other writer writes
during its reads, and it reads no mix.

**Records.** A record is written once, at the end of its region's log,
or written again with the same bytes (§R6.4 step 2, and a change's
`Index` after a failed `Index` sync, §R6.3). A mixed read of
one is a mix of it and the bytes before it, which belong to an earlier
use, are zeros, or are the same bytes. Such a read does not check,
except by the 2^-32 chance, so the log reads as ending before the
record, as a read made before the write would.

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
`Blobs` record written there by a move, or by the parts of one `Index`,
all of whose writes and syncs returned, for a cold region (its header
block's end when there is none), and 0 for the newest head region. A
writer open starts from the `end` the newest `Index` gives a region it
lists. A writer open that finds a region in use that the newest `Index` does
not list and no later header names gives it its header block's end,
whatever records read there: they may not be on the disk. A cold region
whose `Blobs` records the catalog names past the `end` so found (a
`MoveBlobs` after the newest `Index`, in a cold region it does not list
or past the `end` it gives) gets instead the end of the last record the
catalog names there. Those records are on the disk: the open's log up to
there is synced (§R6.4 step 2 writes and syncs the base's tail; a change
in progress names a synced `prev_end`), and a `Blobs` record is synced
before the `MoveBlobs` that names it is written (§R7.4 step 3).
`high_seq`, after the list, is the highest `seq` the writer had written
in any region header or tombstone when it wrote the `Index` (§R8.3;
§R2.7 says why tombstones count). A writer open's next `seq` is also
above every `seq` a `MoveBlobs` in the base's log names (§R8.3).
The section is as of its `Index`: it gives each region's role and `end`
to `verify` and to tools, and a region it lists may since have been freed
and reused. Which regions are in use is decided from the catalog (§R5
step 5, §R7.2), not from this section. The growth position is one past
the highest position the file's length holds.

### R3.1 `Index` parts

**Choice 11 (decided).** An `Index` may hold some of its `Segments`
entries and some sources' metadata in *parts*: immutable blobs in cold
regions, each in a `Blobs` record of its own (§R2.6), named from the
`Index` by reference. A part is synced before any `Index` that names it
is written, and is never changed. The `Index` names its parts in a
section `Parts` (code `0x8b`, high bit set):

```
Parts    := u32 count, count × part
part     := u8 what, u32 source_id, ref body, edits
edits    := what 0: u32 removed, removed × str key
            what 1: u32 entries, u32 dead_len, dead_len × u8 dead
```

The `body` of a part, the bytes its `ref` names:

- `what` 0, a source's metadata: the source's `metadata` map as of the
  part, in the `Sources` section's encoding of a map. A source has at
  most one such part.
- `what` 1, segment entries of one source: `u32 entries, entries ×
  (u32 stream_id, entry)`, where `entry` is a `Segments` entry (§4.1,
  with §R3's `seq` in each `ref`), ordered by `stream_id` then the
  segment's `seq`. An entry's *ordinal* is its position in this list,
  from 0. A part holds at most 1 MiB of entries (a writer constant,
  which a reader does not enforce). The
  `entries` of the part's `edits` in the `Parts` section must equal the
  body's `entries`; a part whose counts differ is damage (`Corrupt`).

A `ref` to a part carries its region's `seq`, as a blob's does, and
§R3's rule holds: a part whose region now holds another `seq` is gone.

**The catalog an `Index` states.** An `Index`'s catalog is its inline
sections with its parts merged in:

- *Metadata.* For a source with a `what` 0 part: the part's map, less
  the keys `removed` lists, then the `Sources` entry's inline `metadata`
  map over it, an inline key replacing the part's. For a source without
  one, the inline map, as FORMAT-v6 says.
- *Segments.* For each stream: the entries of its source's `what` 1
  parts whose `dead` bit is clear, and the stream's inline `Segments`
  entries, merged by `seq`. `dead` is either empty (`dead_len` 0, no
  entry dead) or `ceil(entries / 8)` bytes, bit `i % 8` of byte `i / 8`
  set for a dead ordinal `i`. A segment stated twice (in two parts, or
  in a part with its bit clear and inline) is damage (`Corrupt`), as is
  a `dead_len` of another length, an entry of a stream the `Streams`
  section does not define, or a part of either `what` that names a
  source the `Sources` section does not hold. A reader ignores `dead`
  bits past `entries` in the last byte, and `removed` keys the part does
  not hold or that repeat; it accepts a metadata part with an empty map
  and a `Segments` part with no entries.

The log after the `Index` applies to this merged catalog exactly as
FORMAT-v6 §3 says; no operation names a part.

**Frozen entries.** A part never changes, but the catalog does. Each
`Index` states how the catalog now differs from every part it names:

| what changed since the part was written | how the next `Index` states it |
|---|---|
| a segment of a part dropped: `DropSegments` (retention, `delete_segment`, a compaction's inputs) | its `dead` bit set |
| a segment of a part replaced in place: `SegmentIndex`, or `MoveBlobs` (which changes its data or caller-index `ref`) | its `dead` bit set, and the entry at its current value inline in `Segments` |
| a segment added, a compaction's merged segment included | inline in `Segments`, as any new entry |
| `PatchMetadata` of a source whose metadata is in a part | a set key in the inline `metadata` map; a removed key that the part holds in `removed` |
| `SetIdentity` of such a source | the part is no longer named; the source's metadata is inline again (and may move to a new part) |
| `SetLabels`, `SetOrigin`, `SetComplete`, `SetHeartbeatInterval`, `Beat` | nothing: labels, origin, `complete` and the heartbeat fields are never in a part; they stay in the inline `Sources` entry |

So an open never brings back a dropped segment or an old `ref`: the
part's copy of the entry is dead in every `Index` written after the
change, and before that `Index` the change is in the log, which the open
applies.

**The writer** keeps five rules (writer rules and constants, not format
requirements):

- *Moving entries.* Before it writes an `Index` whose inline size would
  exceed T = min(`region_bytes` / 4, 2 MiB), it moves inline `Segments`
  entries into new parts, oldest `last_ts` first, one source at a time,
  then sources' metadata, largest first, until the `Index` is at most T
  or nothing more can move. An inline entry that replaced a dead one is
  moved like any other.
- *Rewriting a part* (**decided 2026-12-18**, the owner's option (a)).
  Decided each time an `Index` is written, from the part's `dead` bits.
  A part whose every entry is dead is not named again. Otherwise, take
  the part's entries in order of `last_ts` (oldest first): the dead ones
  before the first live one are its *dead prefix*, the entries retention
  drops. A part whose dead entries outside its dead prefix are half or
  more of its entries is not named again: its live entries return
  inline, and the same `Index` moves them into new parts. A part dying
  from its old end is left until it dies whole. A metadata part is
  rewritten when its `removed` list and the inline map over it together
  exceed half the part. So dead entries outside dead prefixes are at
  most about half of the part bytes in use; dead prefixes are bounded by
  the parts that retention has reached and not finished, which the
  `last_ts` order of moving keeps to a few per source (an entry restated
  inline and moved again later puts an old entry in a newer part; how
  many such parts a buffer holds is unmeasured, plan step 5); and the
  bitmaps cost 1 bit per entry of a part with any dead entry, at most
  `ceil(entries / 8)` bytes per part named.
- *Writing parts.* New parts go into the open cold region (opening one,
  its header synced, if needed), and are synced before the `Index` that
  names them is written. At a region change (§R6.3) they are written and
  synced before the new region's header.
- *Taking a part.* A new part is taken only when the `Index` naming it
  is shorter than the same `Index` without it. A source whose next part
  would not shorten the `Index` keeps those entries, or that map, inline:
  a metadata map no longer than its `Parts` entry is never moved. An
  `Index` that, so planned, does not fit an empty region is refused
  before any part is written.
- *The parts cost.* The writer keeps the cost of reading, checking and
  merging the parts that the `Index` records of the base region's log
  name, as dendro's reader charges it ("Reading", below), at most half
  the limit that reader sets from the file's length. Before an `Index`
  inside the head region that would take the cost past that, it changes
  region instead (§R6.3): the new region's `Index` is the only one of
  its log. A writer open reads the cost from the base's log. Without
  this rule, a small inline `Index` over large parts, written again at
  each close of a file reopened again and again, makes a file that the
  reader refuses as `Corrupt`.

**What does not move.** `Archive`, `Streams`, `LiveRecords`,
`CallerRuns`, `ClockOffsets`, `Bounds`, `Documents`, `Regions`, `Parts`
itself and each source's inline `Sources` fields stay inline. Of these,
`Documents` grows with document revisions, `CallerRuns` with caller-row
runs and `ClockOffsets` with observations, none measured for long
recordings; a later 6.x may give them a `what` code of their own
(§14.6's high-bit rule applies to `what` as to section codes: a reader
refuses a `what` it does not know).

**Reading.** An open reads each part an `Index` names once, checks its
CRC and its region's header (§R5 step 4), and keeps it by `(seq, offset)`,
since it never changes; a refresh reads only parts it has not seen
(§R8.2). A dead entry's `ref`s are not in the catalog the `Index`
states, so §R5 step 5 does not check them, and the region they name may
since have been freed or reused. A reader may refuse, as `Corrupt`, a
file whose parts cost more to read, check and merge than a limit it
sets from the file's length; dendro's reader sets eight times the
file's length plus 1 MiB, and charges each body it reads its length,
each part it merges its body's length, and, for an `Index` whose parts
it checks without merging, 16 bytes for each `Segments` entry. One-source buffers have no parts: their `Index` (about 1.1 MB
at 4 hours of retention) stays below T.

## R4. Cadence

A head region starts with an `Index` (written at the region change,
§R6.3). The writer also writes one inside the region:

- before a cleaning frees a region whose state operations no later `Index`
  covers (§R7.4);
- before `Closed` at a clean close (§4.4).

It writes none on §4.3's cadence and none after a retention pass. Before
any `Index`, it moves entries into parts if the `Index` would exceed T
(§R3.1). Open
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
2. Read the file's length, then the region header at every position it
   holds whole. This is the *header vector*. Per position it holds
   `(seq, nonce, role, head_seq)` for a header or a tombstone that checks
   (`role` 2 for a tombstone, §R2.7). For a block that does not check it
   holds the block's bytes; a reader may keep a 128-bit hash of them
   instead. Round 5 recorded "does not check" alone, and `(seq, nonce)`
   alone for a tombstone, though a writer open and §R8.2 use a
   tombstone's `head_seq`. A header with a `role` above 2 is refused
   (§R2.2). A last position the file holds only in part is not in the
   vector: no header a power loss left there had its sync return (§R6.4,
   "A position held in part").
3. Take the head region with the highest `seq`. If the vector has no
   head region, the attempt fails at this step (a writer may have freed
   the head while the vector was read, or the file is damaged): see
   "Errors and the header vector" below. If its `Index` checks, it
   is the base. If not, a region change was in progress (a power loss or a
   kill between the header's sync and the `Index`'s, or a failed `Index`
   sync), or the `Index` is damaged. The writer writes nothing after the
   `Index` before its sync returns, so search the rest of the region for
   an 8-aligned record that checks under it and whose `number` is above
   the header's `first_number` and at most `first_number + region_bytes /
   64`. If one is found, read the `Index` again: the writer may have
   finished it meanwhile. If it now checks, restart at step 2; if not,
   the attempt fails at this step. If none is found, the region is a
   change in progress, and the base is the head region its `prev_seq`
   names, read to its `prev_end`; if that region's `Index` does not
   check, the attempt fails at this step.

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
4. Read the base's `Index`, then every part its `Parts` section names
   (§R3.1), in any region, each checked by its CRC; merge them into the
   catalog; then read the log (§R2.4), applying it. An `Index` later in
   the log replaces the catalog as FORMAT-v6 says, and its parts are read
   the same way (a part already read is not read again). Then read the
   metas of the records `LiveRecords` names, in any region. When a live
   record's meta or a part does not check, read its region's header
   again: if it changed, restart at step 2. If not, and the record is in
   a head region, past every `prev_end` that names that region, with no
   record after it that checks, it is a failed commit whose pages the
   kernel dropped (§7), not damage: restart at step 2, and the next
   attempt's log ends before it. Otherwise the attempt fails at this
   step.

   Every reference of each `Index` in the log, the base's first and every
   later one, must name a region whose header holds its `seq`: each `ref`
   and record offset of its inline sections (§R3), each part its `Parts`
   section names, each `ref` of a live entry of a part, and each record
   its `LiveRecords` lists. A reference that does not fails the attempt,
   with step 5's outcome for a mismatch. A dead entry's `ref`s are not
   checked (§R3.1). This is what §R7.2's `Index` hold protects: an
   earlier `Index` in the log is checked as the newest is, though the
   commits after it may have removed what it names.
5. Every `(seq, offset)` the resulting catalog names, and every part its
   `Index` names, must lie in a region
   whose header holds that `seq`. A mismatch means the writer freed or
   reused a region during the open: a reader restarts at step 2; a writer,
   which holds the lock and so sees no movement, reports `Corrupt`. The
   equal-vector rule below applies here too: a reader whose two
   consecutive attempts read the same header vector and meet the same
   mismatch reports `Corrupt`, since nothing moved (a damaged header, or
   a plain copy of a live file). Items
   are never dropped for a mismatch: retention is by operations in the log
   (`DropSegments`, `RetireRows`), and the writer frees a region only after
   the commits that removed its items are durable and only while no
   `Index` in the base's log names anything in it (§R7.2, the `Index`
   hold). So neither the catalog a log read to its end builds, whose
   items the durable commits left live, nor any `Index` in that log,
   whose references step 4 resolves, names a region that has been freed:
   the first because the commits that removed its items are durable, the
   second by the hold. A dead entry of a part is not such a reference
   (§R3.1). No operation in the log refers to bytes outside its own
   record, except a `MoveBlobs`, whose `to` names a cold region (§R7.8). That region may have been
   freed since: a later operation in the same log drops the segment or
   moves its blob again, no `Index` names the region, and §R7.2 frees
   it. So an open does not resolve a `MoveBlobs`'s `to` when it applies
   the operation, only the references of the catalog it ends with (this
   step) and of each `Index` (step 4). A refresh that meets such a
   `MoveBlobs` can find the region gone and open again (§R8.3); the
   open applies it without resolving it. The `Regions` section is not
   compared with the vector: it is as of its `Index`, and a region it lists
   may since have been freed and reused.
6. Read the length and every region header again. If the vector
   changed (a value differs, or the length holds another position),
   restart at step 2. Two blocks that do not check are equal only when
   their bytes are. After eight restarts, fail with `Evicted`.

   **Why an equal vector means nothing moved.** Headers only increase
   (§R2.7). A position read with the same value at step 2 and step 6
   held that value throughout: its durable value cannot fall, and a
   value written in between is higher and stays visible, unless its sync
   fails and its page is dropped and evicted (below). Every position's
   interval contains the time from
   the end of step 2 to the start of step 6, when steps 3 to 5 read; so
   no region was freed, reused or added while they read. Before round 5,
   when a freed header block was punched, a region freed and reused and
   freed again between the two reads read as zeros at both, and the
   comparison proved nothing (the journal entry's "Round 5"). The one
   way a value can return is a header or tombstone write whose sync
   failed and whose page the kernel dropped and then evicted. A header
   whose sync failed belongs to an attempt that never completes; its
   change completes, if at all, under a later header at another
   position (§R6.3), so the open builds the catalog of the base either
   way; a tombstone
   whose sync failed leaves its region unpunched (§R7.3), so its items,
   which no durable catalog names, are still its old use's bytes.

   **Mixed reads (§R2.8).** A read at step 2 or step 6 can overlap a
   write of the block. Round 5 compared every block that does not check
   as one value, "does not check", so two mixed reads at one position
   compared equal. The same held for a mixed read against a block that
   was torn or never written. The round-6 review's trace, given for the
   refresh's probe (the journal entry's "Round 6"), has the same shape
   here. A head header written and completed at that position between
   the two reads is missed, and steps 3 to 5 may have read across the
   change. Blocks that do not check are now compared by their bytes.
   Two equal values at one position are then one of two things:
   - a value the block held, as above;
   - two reads of one mix, made during one write. While that write was
     in progress the writer wrote nothing else (§R2.8), so the file held
     still while steps 3 to 5 read it.
   The open reads such a block as free, which is right while its write
   is in progress. The write is a new use's header, before any record of
   the use, or a tombstone, written after the commits that free the
   region are durable, so the catalog of a log read to its end names
   nothing in it (step 5). A new use's header is never written over a
   header of its own change, whether that header's sync returned or
   failed (§R2.8, §R6.3's retry). A mixed read at one step and not at the
   other makes the vectors differ, and the attempt restarts. Two mixes
   of different writes are equal only by chance (§R2.8).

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
   The sweep's model frees a region as soon as nothing in it is live
   (the journal entry's `regionmodel.rs`). Under §R7.2's `Index` hold,
   frees collect and come together after a region change, which is
   itself a change of the vector, so a burst can be larger than these
   figures. That is not measured.

**Errors and the header vector.** This replaces §4.2's "Errors and the
length" and step 6. An attempt that fails at step 3, 4 or 5 reads every
region header again and restarts at step 2, the restart counted against
the limit of step 6. Two consecutive attempts that read the same header
vector and fail at the same step on the same record or item report that
error (`Corrupt`), never `Evicted`; no step reports an error on one
attempt alone. A region freed between two reads of one attempt shows
its tombstone at the second (§R2.7), so the vector changes and the
attempt restarts; what one attempt cannot tell apart is a record that
fails because a moving writer changed it and one that is damaged, and a
comparison across attempts on an unchanged vector does. (Before round 5
a freed region read as zeros at both reads, and the vector did not even
show the move.) Two attempts that fail the same way on the same
vector mean a damaged header or a damaged live record in a file whose
regions did not change: damage, not a writer moving. The file's length is not
evidence: a region's bytes change without it, and a region added at the
end changes the vector too.

Cost: one 4 KiB read per region, one `Index` and its parts (about 30 of
up to 1 MiB for a one-source recording at 14 days), the base region's
records, the live records' metas, and the vector again. No backward
search.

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
is refused (an `Error::Message` naming its length); the `Writer` splits a seal batch into
several commits, and a segment larger than that into two segments of half
the rows each, as the ring draft's Choice 4 D does.

### R6.3 Region change

The base is the last head region whose `Index` sync returned. A change is
in progress from its header write until its `Index` sync returns.

1. Take the new position: the free region with the lowest position, or,
   if none, the growth position (§R7.3). If the new `Index` needs new
   parts (§R3.1), write them into the open cold region and sync them
   first.
2. Write the region header with `seq` one more than the highest in the
   file, tombstones included (§R8.3; §R2.7 says why), a fresh `nonce`, and `prev_*` describing the base: `prev_end` is
   the end of the last commit (or `Index`) in the base whose sync
   returned, so every byte before it is durable before the header is
   written. A marker after that commit is outside the log (§R2.3, §R2.4).
   Sync.
3. Write the `Index`, then sync. The new region is the base.

4. Punch the left region from the block after its `prev_end` to its end:
   the zeros ahead of its log (§R7.5) and any unused tail.

The change also ends §R7.2's `Index` hold for every region that only an
`Index` in the left region's log named: once the new `Index` is durable
(§7's full sync), each such region that the new `Index` does not name
and that meets §R7.2's other conditions is free, and is freed as §R7.3
says, in one batch; one that a condition still keeps, such as the
uploader's floor, is freed later, when that condition holds.

If step 1's parts, step 2 or step 3 fail, the change is retried at the
next commit, with the same `prev_*`. Where the retry starts, and where it
writes, depend on what failed (round 9, the owner's choice 13):

- **Step 1's parts.** No header was written. The parts are written
  again, and the change goes from step 2.
- **The header's write or sync.** The change goes from step 2 at
  **another position**, with `seq` one more again and a fresh `nonce`.
  The position is taken by §R6.4 step 1's rule: the lowest free position
  (§R7.2) that the writer does not hold and whose header block is a
  tombstone or does not check, or else the growth position. The position the failed attempt
  wrote is *held* (below). The writer does not write its header block
  again until the change has completed.
- **The `Index`'s write or sync, after the header's sync returned.** The
  change goes from step 3: the writer writes the `Index` again, the same
  bytes from memory, and syncs. It does **not** write the header block.
  The catalog those bytes hold is still the base's to `prev_end`, since
  no commit is written while a change is in progress, and the parts they
  name were synced before the header. The `Regions` section can be stale
  by then: the writer may have freed a region or opened a cold one while
  the change waited. That is harmless. Its list is as of its `Index` and
  is not compared with the header vector (§R5 step 5), and its
  `high_seq` is then below the highest `seq` written, which only lowers a
  bound that §R8.3 also takes from the vector. The rewrite covers the
  whole `Index`, so it dirties every page the `Index` occupies, and the
  next sync covers them even if the failed sync dropped them, as §R6.4
  step 2's rewrite does. The region is a change in progress, not a head
  region the writer has left, so §R6.4's rule against writing again in a
  region after a failure does not apply to it. The model's round 5 (its
  own PR) checks this form, the attempt's `Index` again from memory over
  whatever the page cache holds (its `IdxSame`): `reg_r6_retry_idxsame`
  (18,359,460 distinct states, depth 139), `reg_r6_mixed_idxsame`,
  `reg_r6_hsb_idxsame` and `reg_r6_reissue_idxsame` pass every invariant
  with it. (The bare `reg_r6_retry` is a different result, 30,963,901
  states, depth 140.)

**Held positions.** A position that a header attempt of a change left
behind, at a live writer's retry or at a writer open (§R6.4 step 1), is
*held* until the change has completed, its `Index` sync returned. The
writer then frees it as §R7.3 frees any region: a tombstone, with a
`seq` above the completed head's, its sync, then a punch of the rest.
Within one live handle, every position it holds is freed that way, and
nothing else in that handle writes to it meanwhile. Until then it is not
free (§R7.2): a later sync may have made its header durable, and that
header names the base as `prev_seq`. A writer open holds nothing from a
dead handle, so it may take a position the dead writer held, if its
retry header was torn or its page was dropped and evicted (its header
block is then a tombstone or does not check, §R6.4 step 1). This is safe
because, after a kill, a block that does not check through the page
cache cannot later become durable as that header. At a position left by
a failed header write or sync, no `Index` was written, since the failure
stops the attempt before step 3, so no catalog item names it. At a
position left after its header synced (an `ENOSPC` move after a failed
`Index`, below, or a writer open's in-progress position), an `Index` may
have been written and may persist; it names the base's catalog and
parts, and §R7.2 holds those parts until the change completes. A writer
killed before the tombstones leaves the headers. `verify` accepts any
number of them, and a writer open frees them once the change it
completes has completed (§R6.4).

**The cap.** Each failed header attempt holds a region until the change
completes, so repeated header failures consume regions; round 8's retry
at the same position consumed none. Each position a handle comes to hold
(after a failed header write or sync, or an `ENOSPC` move after a failed
`Index`) counts once, when it becomes held, as a region left after a
failure toward §R6.4's limit: when the regions left and the positions
held, so counted, exceed max(2, a quarter of the regions in use) within
one hour of commits, the writer stops with the last error. The quarter
limit is the bound in general. A failed commit is also a dropped tick
(§R6.4), and the change holds back every commit until it completes, so
the dropped-tick limit (`MAX_CONSECUTIVE_DROPPED_TICKS`, 30 in today's
`Writer`) bounds the failures it counts: today's `Writer` calls
`health.dropped` for tick, caller-row, clock-offset and floor-read
failures. Seal, retention, metadata and identity failures only log a
warning, and they do not reset the count. A commit is not one attempt,
though: today's `Writer` retries a retryable failure (`with_retries`,
with `RETRY_BACKOFF` of 3 entries; `Error::is_retryable` takes `EIO` and
`ENOSPC`) before it counts a drop, so one dropped tick can be 4 header
attempts and 4 held positions, and the dropped-tick bound is 30 × 4,
about 120 per handle. The quarter limit stops the writer sooner when
max(2, regions/4) is below 120, that is, with fewer than about 480
regions in use. The writer stops at whichever limit it reaches first.
The count is per handle. A writer open's in-progress position, left by
an earlier handle, is held but not counted, so held positions can
accumulate across repeated writer opens that each fail to complete the
change; every one is freed once a change completes. Either limit leaves
a stopped writer, as on any failing disk, and the next writer open
completes the change elsewhere and frees what was held. A stopped
writer returns its error for a commit, an `Index` on request, a region
change and a cleaning operation, and writes nothing for them. Its
periodic sync (`sync_if_due`) does not check whether it stopped: it can
still write an owed marker when no change is owed, run §7's full sync,
and issue the tail punches of left head regions queued before it stopped
(step 4). Its close (§R6.5) writes its `Index` and `Closed` when no change
is owed and they fit the head region; otherwise it returns the error. A
held region costs its header block, 4 KiB allocated, and, when it came
from growth, one region of the file's length, all a hole but that block.
An `Index` failure holds nothing: its retry stays at the position, and
spends no `seq` and no region.

**Why another position** (round 9). Round 8 retried a failed header
write or sync at the same position, writing a new header over the
attempt's header H(s), on the ground that H(s) was not synced. But a
header whose own sync failed can still reach the disk, through a later
sync of anything in the file or a cache flush that succeeds later, as
§R6.4 says of a failed record. On Linux the header's write can complete
while the cache flush (`REQ_PREFLUSH`) fails, and the next flush that
succeeds makes it durable. On FreeBSD, on illumos, and on NFS for some
errors, the page stays dirty after the error, and a later sync writes
it. And the error a sync reports through Linux's errseq can come from
another page of the file. (These come from reading the sources, not from
a measurement.) The writer cannot tell which happened, and a reader
cannot tell "its own sync returned" from "a later sync covered it". The
model's round 5 (its own PR) found the failure under round 8's rule
(`reg_r6_retry_r8`, `ViewsNoExcluded`, a 30-state trace):

1. Header 3's own sync fails.
2. The writer frees region 0. The tombstone's sync returns, and it
   writes header 3's page too.
3. The retry writes header 5 over header 3.
4. An open reads that block mid-write at §R5 step 2 and at step 6, gets
   the same mix both times, takes the base as the newest head, and
   presents commit 4, which header 3, now durable, excludes.

At another position every header write lands on a block that is a
tombstone or does not check, as §R2.8 requires, so a mix of it is a mix
of a free region's block, which a reader rightly takes as free. With the
model's `RetryMove`, which is this rule, `reg_r6_retry` (three
positions, failed syncs, no dropped pages) passes every invariant,
`ViewsSound` included: 30,963,901 distinct states, depth 140.
Round 8 gave up `ViewsSound` here, by the view a dropped and evicted
page gives, through a mix of H(s) and the new header (`reg_r6_retry_sound`
fails it, a 19-state trace); round 9 gives up nothing there without
dropped pages. With dropped and evicted header pages, two failed header
attempts at two positions can both fall inside an open, and that open
gives up `ViewsSound` (`reg_r6_move2_sound`, a 34-state trace). The
draft does not claim `ViewsSound` there (§R8.2); no run found a
violation of `ViewsNoExcluded` or `ViewsCurrent` (`reg_r6_move2`,
stopped at depth 85).

**Why the synced header is not written again.** Round 7 retried every
failure from step 2, at the same position, which wrote a new header over
the change's own header even when that header's sync had returned.
§R2.8 rests on a header block being written only to a region not in use,
and that write broke it. The TLA+ model of this layout (its own PR,
round 4) found the failure (`reg_r6_retry_asis`, `ViewsNoExcluded`,
a 21-state trace):

1. A commit X fails, and a change starts with `prev_end` before it.
2. The header H(s) is synced; its `Index` sync fails.
3. The retry writes a new header over H(s). An open reads that block
   mid-write at both §R5 step 2 and step 6, and gets the same mix both
   times. §R5 step 6 accepts two reads of one mix, and §R2.8 takes a
   mixed block as free.
4. The open takes the base as the newest head, reads it to its end, and
   presents X, which the synced H(s) excludes.

The model passed with a different fix, `FixRetrySame`: rewrite the same
header bytes. In the model the writer checked that the header was still
there and wrote it in one step. A real writer must read the block back,
or write the bytes from memory, and the header's page can be evicted in
between when its sync failed. The model's round 5 builds that form as
`MutRetrySameMem` (`reg_r6_hsb_mem`, `reg_r6_hsb`'s bounds with four
header writes), and it fails `ViewsCurrent` in a 41-state trace:

1. H3 at position 2 fails its sync.
2. Region 0 is freed. Its tombstone, with `head_seq` 3, is synced.
3. H3's page is dropped and evicted.
4. A reader opens. Its vector holds the tombstone and not H3, so it has
   `h` = 2 and the bound 3 (§R8.1), recorded at position 0.
5. The retry writes H3 again with `seq` 3, and the header's sync
   returns. The change completes.
6. The next refresh's probe takes the tombstone at position 0
   unchanged, so the bound applies. H3's `head_seq` 3 is not above it,
   and the view stays behind a synced head.

So a header block is never written twice with the same `seq`, and no
retry writes over a header of its own change. A retry from step 3
writes no header. A retry from step 2 writes one, with a higher `seq`,
at a position that is free. Round 8's same-position retry after a
failed header sync wrote over a header that might be durable; round 9
moves it (above).

**If the `Index` sync keeps failing.** Each commit retries step 3 first
and, while it fails, fails as any failed write does (§R6.4: counted as a
dropped tick). No header is written, so no `seq` is spent and no region
is used. The file holds a change in progress whose header is synced:
readers take the base to `prev_end` (§R5 step 3), and a view's `h` stays
`s`. While a failed `Index` write's bytes are still in the page cache and
check, a reader takes the change as completed instead; the catalog is the
same, and the retry writes the same bytes. The writer stops at the dropped-tick limit
(`MAX_CONSECUTIVE_DROPPED_TICKS`), as on any failing disk. A writer
killed or stopped meanwhile leaves the change to the next writer open
(§R6.4 step 1).

**`ENOSPC`** (§R7.6). A header failure's retry moves anyway; under
`ENOSPC` it prefers an unpunched free region among those step 1's rule
allows. An `Index` failure under `ENOSPC` may move too, to an unpunched
free region, writing a new header there from step 2 with the same
`prev_*`. The position it leaves, whose header was synced, is held and
freed as above, and counts toward the cap. Its `Index`, if its bytes
persisted, names parts, so §R7.2 holds them until the change completes.
Three rules choose a position, each for its case. A first
header (§R6.3 step 1) takes the free region with the lowest position: a
change starts from the free set and nothing is held yet. A header retry,
and a writer open completing a change, take the lowest position whose
header block is a tombstone or does not check, because a block whose
header checks may be a held header that a later sync made durable. The
`ENOSPC` move after a failed `Index` takes an unpunched free region,
because it needs space, and a punched one would have to be allocated
again. An unpunched free region is mostly one whose tombstone failed
(§R7.3), and its old header still checks. The first header and the
`ENOSPC` move draw from the live writer's free set, which knows the
region is free and not held (§R7.2), so both may take it; step 1 also
prefers an unpunched region under `ENOSPC`. Only the header retry and
the writer open, which may meet a held header, use the "tombstone or
does not check" test, and it skips such a region.
Once the change completes, a header held at a position names the base
as `prev_seq` without being the newest head, and no catalog item names
it. No commit is written until the change completes.

A cold region is opened the same way with `role` 1 and no `Index`; its
header is synced before any `Blobs` record, blobs or a part, is written
into it.

### R6.4 A failed write or sync; writer open

After a write or sync of a record in the head region fails, the writer
does not truncate, write again or sync again in that region. It leaves it:
the failed commit is reported failed (§7, dropped ticks); the next commit
changes region first, with `prev_end` at the end of the last commit whose
sync returned and `prev_abandoned` 1. A failed `Index` of a change is
retried at the same position, so repeated `Index` failures do not
consume regions; a failed header write or sync is retried at another
position, and holds the one it leaves until the change completes
(§R6.3). If the regions the writer leaves after failures and the
positions it holds (§R6.3, "The cap"), together, are more than
max(2, a quarter of the regions in use) within one hour of commits, it
stops with the last error (§R6.3, "The cap"). This
replaces, inside a handle, §2.4's truncate of a failed append and §7's
rewrite of unsynced bytes. A failed record can still become durable (a
later sync in the file, or a kill before the writer leaves the region), so
the regions it names outside its own are held until the writer has left
(§R7.2).

A writer opening a file reads it as §R5 does, under the lock, syncs the
file's directory before it reports any commit durable (a create killed
between its rename and its directory sync leaves a name that a power loss
can remove, FORMAT-v6 §9), clears a position the file holds in part
(below), then:

1. If a change is in progress, it completes the change at another
   position, from §R6.3 step 2, with the in-progress header's `prev_*`,
   the next `seq` (§R8.3), and a fresh `nonce`. The position is the
   lowest that the writer does not hold (§R6.3) and whose header block
   is a tombstone or does not check, or else the growth position. A live
   writer's retry after a failed header write or sync takes its position
   by the same rule, among the regions its free set holds (§R7.2); a
   writer open has no free set yet, and the header blocks decide. Under
   `ENOSPC` (§R7.6) either prefers an unpunched position among those the
   rule allows, before the lowest. A region whose header checks is not taken, even
   if the open's catalog names nothing in it, until the change has
   completed. The open's catalog runs only to the in-progress header's
   `prev_end`, so a cold region that a failed `MoveBlobs` after
   `prev_end` names looks free to it, and §R7.2 must hold it: if the
   writer open wrote its header there and a power loss then tore that
   header, before the in-progress header reached the disk, the left
   region would be the newest head again, its log would hold the
   `MoveBlobs`, and the cold region's header would no longer check
   (`Corrupt` at §R5 step 5; the §R12 row on a writer open's torn header).
   The in-progress position itself is not taken, since its header
   checks. The in-progress header is left where it is, held, and
   freed once the change has completed (§R6.3, "Held positions").
   Nothing in the base is written again: every byte before `prev_end` was
   synced before the header was written, and no marker is owed at
   `prev_end` (§R6.3 step 2). A live writer's retried header (§R6.3)
   relies on the same rule.

   **Why not at the same position** (round 8). The writer open cannot
   tell whether the in-progress header is durable. Its writer may have
   been killed after the header's sync returned, or after it failed, and
   a header whose sync failed stays readable until its dropped page is
   evicted (§R2.7). Either answer at the same position breaks something:
   - Writing a new header over it, as round 7 did, writes over a header
     that may be synced. A read mid-write is a mix, and an open takes
     the base as the newest head and can present a commit the synced
     header excludes (§R6.3, `reg_r6_retry_asis`).
   - Syncing the file and, if the header still reads the same, going on
     from §R6.3 step 3, as the round-7 review proposed, trusts a header
     that may not be durable. A sync does not write a page dropped after
     an earlier failed sync, and on Linux a descriptor opened after that
     failure was reported does not see it, so the sync returns
     (`errseq_sample` in lib/errseq.c samples an error already seen as
     no error; from reading the kernel source, not measured). That is
     why step 2 below writes the base's tail again rather than only
     syncing it (§7's open-time rewrite). The change would complete and
     take commits under a header that is only in the page cache; when
     its page is evicted, the position reads as its earlier value, the
     base is the newest head again, and every commit since is gone. The
     model's round 5 (its own PR) shows it: with this open
     (`MutOpenReadBack`), the header's sync fails and drops its page,
     the writer is killed, the open's sync and read-back find the header
     unchanged, the change completes on it, and the writer frees the
     durable base (`reg_r6_orb_drop`, `PunchSafe`, a 12-state trace).
   - Writing the same bytes again, from what the open read, is the
     model's `FixRetrySame`, and fails `ViewsCurrent` once the page is
     evicted between the read and the write (§R6.3).

   At another position the new header is written to a free region, as
   §R2.8 requires, with a `seq` above the in-progress header's. Until it
   is synced the in-progress header, if still readable, shows the change
   in progress; after, the new header is the newest head. The cost is
   one more region in use until the in-progress position's tombstone,
   and the allocation of a header block and the `Index`'s blocks, which
   completing at the same position also needed after a punch. Only a
   writer open after an unclean end during a change pays it. If
   completing the change fails, the open still returns the writer, as
   after any failed write; it frees no region (below), and each commit
   retries the change first, as §R6.3 does, until one completes it. On a
   full volume that can leave the file stuck, with no commit possible
   until space is freed outside it (§R7.6, "A change stuck on a full
   volume").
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

It then runs §7's full sync and frees (§R7.3: a tombstone, a full sync,
then a punch of the rest) every region that is neither named by the
catalog, nor named by an `Index` in the base's log (§R7.2's `Index`
hold: a part it names, or any reference it holds, inline or in a part;
§R5 step 4 decodes each of them), nor the base, and whose header checks and is not a tombstone: a writer
killed between freeing a region and writing its tombstone leaves such
regions, and so does one killed after writing parts and before the
`Index` that names them was durable. When step 1 completes a change in
progress, these frees wait until that change has completed, its `Index`
sync returned; the new `Index` then names the parts the open keeps. If
completing the change fails, no region is freed: the regions stay held
as §R7.2 holds those a failed record names, until a change completes.
Without the wait, a writer open that frees a region a failed `MoveBlobs`
names, after a kill between the change header's write and its `Index`,
then has its own header torn by a power loss: if the in-progress header
never reached the disk, the left region is the newest head again, its
log holds the `MoveBlobs`, and the catalog names a punched region (the
TLA+ model of this layout, its own PR: `reg_asis_open_punch` fails
`WriterReopens`, `reg_hold_open` passes; the model's writer open retries
at the same position, round 7's rule, and the hazard is the same at
another).
A change in progress has no `Index` that checks, so it names no part;
the parts a failed attempt wrote are dead bytes in their cold region,
and the writer open's `Index` is built from the base's catalog, moving
entries into new parts as §R3.1 says.
The catalog here is the one the open read, which includes any failed
commit or `Index` whose bytes persisted and which step 2 made durable; a
cold region such a `MoveBlobs` or `Index` names is named, and kept. A
region whose header does not check (torn, or never written at growth) is
free and left as it is. The writer open never truncates (§8.1's
truncation does not apply).

**A position held in part.** Before it writes anything else or issues
any `seq`, when the file holds its last position only in part (the
file's length is past the position's start and short of its end), the
writer open writes zeros over the part of that position's header block
the file holds, whatever the block reads, and syncs. A failed write or
sync fails the open. The block then
reads as zeros, as at a growth position whose header was never written
(§R12), and the next change that takes the growth position writes its
header there as at any other.

A live writer never leaves a header at such a position: a growth
extends the file to hold the region whole before it writes the header
(§R6.3, §R7.3). A power loss can, on a filesystem that does not keep
the extension before the later write: it can keep the header's write,
and the length that covers it, and lose the earlier extension to the
whole region, so the file ends inside the position, at most 4,096 bytes
in. The simulation's ext4 mode keeps that order and does not reach the
case; its xfs mode, which moves the length when a write lands whole, and
`CrashMode::Adversarial` do. The header's sync never returned, so
nothing was written after it in that region, and the open does not see
it: the header vector holds only positions the file holds whole (§R5
step 2), so its `seq` is not counted toward the next (§R8.3). Left in place,
it reads again once a later growth makes the file hold the position
whole and the power fails after that growth's length change and before
its header is written. By then its `seq` can be in use at another
position, and every open fails with `Corrupt` (two regions with one
`seq`, or a reference to a region whose header holds another). Or it is
the newest head header in the file, a change in progress whose
`prev_end` can be before a commit that opens since have presented: a
failed commit whose bytes persisted and that step 2 wrote again and
synced.

Zeroing is safe in every order of loss. The open writes nothing else
until the zeros' sync returns, so no `seq` is issued, and no growth
written, while the block can still read as the header after a power
loss. If the sync fails or the power fails first, the next open writes
the zeros again and syncs. It does not trust a read of zeros: after a
failed sync the page cache can read the zeros while the disk still
holds the header, and a later sync that returns does not write a page
the failed one dropped (step 2 above writes the base's tail again for
the same reason). A torn write of the zeros leaves the header as it was
or a block that does not check; the next open writes over either. After
the sync returns, a later growth's lost header leaves the
block as zeros, which is free. The cost is one write of at most 4 KiB
and one sync per writer open, only while the file holds a position in
part: from such a power loss until the next growth. No reader sees the
change: no vector holds the position, a refresh's probe
reads only positions the file holds whole (§R8.2 step 3), and the bytes
a view records beyond its vector's length are zeros, which the block
now holds. A writer open whose read of the file (§R5) succeeds treats a
file cut short from outside inside its last region the same way, so that
region's header is not recoverable after it. When the catalog names
something in that region, the open fails first (§R5) and writes nothing.
Two other ways
were weighed:

- **Counting the header's `seq`** toward the next `seq`, and leaving
  the header. The open's own change takes the growth position when no
  lower position is free. If its header is then lost after its length
  change landed, the old header is the newest head again, a change in
  progress, and the base is read to its `prev_end`, which can drop a
  failed commit that step 2 made durable and a view presented. And the
  count needs the open's read to show the header, which a page cache
  holding an earlier open's dropped zeros does not.
- **Cutting the file** back to the position's start. The file is never
  truncated (§R2.8 rests on it), and zeros reach the same state with a
  data write.

### R6.5 Close

A clean close writes the owed marker, an `Index` and `Closed` in the head
region (changing region first if they do not fit), and runs §7's full
sync. It punches the zeros ahead of the log in the head region (§R7.5)
after the sync. It never rebases and never truncates.

## R7. Space

### R7.1 What is live

An item is live while the catalog names it: a live row's record, a
segment's data and caller index, a caller run's record, a document
revision's body, a stream's `rows_from` record, as §10.2 lists.
`Streams.carry` names a stream's `carry` record but does not keep it
live (FORMAT-v6 §8.1, §10.4): the record is live while it holds
something live, like any record. The writer keeps a live-byte count per
region in use, updated by each commit: a record adds its bytes to its
region; an operation that removes an item (`RetireRows`, `DropSegments`,
a seal, `DropCallerRows`, a carry or a move) subtracts the item's record
bytes once its record holds nothing live. A `MoveBlobs` adds the bytes of
each `Blobs` record it names to its cold region, and a revision's body
is an item like the others: a `CarryDocument` moves it, and a record
that holds only a deletion revision holds nothing live. Per-record detail is computed
only for a region being cleaned, by walking the catalog's references
into it.

A part (§R3.1) counts as live while an `Index` in the base head region's
log, or in a change in progress, names it. Its whole `Blobs` record
counts as live in its cold region, whatever its `dead` bits; the rewrite
rule of §R3.1 keeps dead entries to about half of a part.

The live-byte count is not the test for freeing. A region whose count
is 0 is still kept while an `Index` in the base's log names anything in
it, an inline reference as well as a part, a `carry` offset included
(§R7.2, *the `Index` hold*):
an operation that removes an item lowers the count at once, but an
earlier `Index` that names the item is still in the log, and an open
decodes it.

### R7.2 Free regions

A region is free when all of these hold:

- it is not the base head region, nor the region of a change in progress,
  nor the open cold region (the one `Blobs` records are being written to);
- its live-byte count is 0;
- the commits that removed its last live items are durable;
- *the `Index` hold:* no `Index` in the base head region's log, nor the
  `Index` of a change in progress, names anything in it. An `Index`
  names a region when a part it names lies there, or any reference it
  holds does: a `ref` or record offset of the catalog it states (§R3.1:
  its inline sections with its parts merged, dead entries left out),
  or a record its `LiveRecords` lists. An open reads the base's first
  `Index` and every later one in the log, with their parts, and
  resolves every such reference in each (§R5 step 4), before the
  commits after them remove anything; so a freed region that an earlier
  `Index` there names makes the open `Corrupt`. This holds whatever the
  live-byte count: a region that holds no live byte, because the
  commits after the `Index` removed its items, is kept all the same. It
  is freed only after a region change whose new `Index`, the first of
  the new base's log, does not name it, once that `Index` is durable. A dead entry of a part is not a
  reference the `Index` holds, so the hold does not keep the region its
  `ref`s name (§R3.1);
- for a head region, a later head region's `Index` (or a later `Index`
  of the current head) is durable, so that no state operation in it is
  needed to rebuild the catalog;
- "durable" here is §7's full sync (`F_FULLFSYNC` on macOS), not the
  per-commit sync: a punch is a metadata change, and on a platform whose
  per-commit sync is a barrier it could otherwise reach the disk before
  the commit that freed the region;
- when an uploader is attached (§R10), it has shipped the record that
  frees the region, as §R10 names it (the latest of: the commit that
  removed its last live item; with the `Index` hold, the opening
  `Index` of the region change that ended the hold; for a head region,
  the opening `Index` of the next head region), and every record before
  it;
- it is not a region that a failed record names outside its own head
  region, until the region change that excludes the record has
  completed: the new head's `Index` sync has returned (§R6.3). Two kinds
  of record name such regions: a `MoveBlobs` (its cold region) and an
  `Index` (the cold regions that hold its parts), whether a cleaning's, a
  close's or a region change's own; for the last, the change that
  excludes it is the retried change, at the same position after a
  failed `Index`, or at another after a failed header write or sync,
  after `ENOSPC`, or at a writer open (§R6.3, §R6.4 step 1). A record whose
  write or sync failed can still become durable: a later sync of
  anything in the file (the next cold region's header, say) or a kill
  before the writer leaves the region makes it so, and a writer open
  adopts it (§R6.4). Without the hold, the region is freed and punched
  at once, and a writer open that adopts the record finds the catalog
  naming blobs or parts in a punched region, which is `Corrupt`. For a
  region change's own `Index`, the new header's sync is not enough: the
  `Index` can persist before its sync returns, and then names its parts
  under a header that checks (§R12). For a failed `MoveBlobs`, round 7
  showed the need with a retried header torn over a synced one, which no
  longer happens (§R6.3): no retry writes over its change's header, and
  a header whose sync returned stays (short of a power loss before the
  next full sync on macOS, §7), so the left region is the newest head
  again only if no header of the change reached the disk, and then the
  hold has not ended. The hold could end at the
  header's sync for that case; it is kept to the `Index`'s, one rule for
  both kinds. Every other failed commit
  names only items in the head region it was written to, which is not
  free while it is the base;
- it holds no blob or part that the writer is still to name: a `Blobs`
  record synced for a `MoveBlobs` not yet committed (§R7.4 step 3), or
  a part synced for an `Index` not yet written (§R3.1, "Writing
  parts"; §R7.4 step 5). Such a region can be closed, with a live-byte
  count of 0, before that record is written: the open cold region
  fills, and the next opens. A blob or part stops being still to name
  when a cleaning stops or a part written for an `Index` fails, as
  §R7.4 says after step 6; it then does not keep its region by this
  condition;
- it is not a position held for a change's failed header attempt, or
  left by a writer open or an `ENOSPC` retry, until that change has
  completed (§R6.3, "Held positions"): its header names the base, and a
  later sync may have made it durable even when its own sync failed.

### R7.3 Freeing, punching and reuse

When regions become free, the writer, for each, writes a tombstone over
its header block (§R2.7); then runs §7's full sync once for all of them;
then punches each region's rest, all but its first block (§10.3's call,
over `[4096 + p × S + 4096, 4096 + (p + 1) × S)`), so a free region
holds one allocated block while it waits. **Choice 4:** punched at once,
the header block excepted. A punch that fails is not an error: the
region stays allocated, its header block is overwritten by the next
use's header, and its old records fail the seeded check.

The punch waits for the tombstone's sync. If the tombstone's write or
sync fails, the region is not punched: it is free to the writer, and its
old header may read again once the dropped page is evicted; the next use
overwrites it. Were the rest punched first, a view still holding an item
of the region could read the old header, over zeros, after such an
eviction, and report `Corrupt` (§R8.3). A region whose old header can
read again was never punched, so its bytes are still its old use's.

A punch queued for a region's use (the zeros ahead and unused tail of a
left head region, §R6.3 step 4) is keyed by its byte range, not by the
region's `seq`. It is dropped when the region is freed, and when its
position is taken by a new header: run after the position's next use
began, it would remove that use's records. The free's own punch covers
the range when the tombstone's sync returns, and a region whose
tombstone fails is not punched at all.

A tombstone costs one 4 KiB write and keeps one 4 KiB block allocated
per free region; the full sync is one per batch of frees (a cleaning
pass, a region change that ends §R7.2's `Index` hold, a writer open), after the full sync that made the freeing commits
durable (§R7.2).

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

**Choice 3 (decided 2026-12-18): F = 1.2,** a writer constant, not a
format field.

A *closed* region is a region in use that is not the base head
region, nor the region of a change in progress, nor the open cold
region (§R7.2's first condition); a closed cold region may hold parts.

While the bytes of regions in use exceed F times the live bytes (the
*loop's test*, below), the writer cleans one closed region: of the
candidates, the one with the fewest live bytes, the lowest `seq` on a
tie. A *candidate* is a closed region whose live bytes are at most half
of what is written in it, and at most half of its *room*, that does not
wait, that holds no blob or part the writer is
still to name (§R7.2: its live items are not all known yet), that no
step has left uncleaned in the same pass, that an earlier refusal does
not still leave (below), in which no read of
a cleaning has failed under the present base head region (below), and
that was in use when the pass began. The room of a closed region is what
an empty region of its role can hold: for a cold region, the region less
its header block; for a head region, the region less its header block
and an `Index` as long as the newest. A head region opens with an
`Index`, which is not live. When that `Index` is half a region or more,
a full head region with nothing dead in it is half live or less, and
without the second limit cleaning would move its rows into the next such
region after every commit. A region the pass itself closes (a cold region its
copies fill, a head region its carries fill) holds what the pass has
just written; a cold region closed small counts its 4 KiB header block
among its bytes, so its copies can be half of them or less, and choosing
it would move the same copies again, into the next such region.

A closed region *waits* while either of these holds:

- this handle has cleaned it in its current use (under its present
  `seq`, §R2.2): steps 2 to 5 are done and their commits synced (step
  6), whatever it still holds;
- its live-byte count (§R7.1) is 0, whatever made it so: retention, for
  one, or a head region whose commits added no live item to it.

No record says that a region was cleaned, so a writer open does not know
it. After an open, a region that an earlier handle cleaned waits if its
count is 0; otherwise it is treated like any other closed region: a
candidate if the definition above says so, and waiting once this handle
has cleaned it. A region that is freed and used again has a new `seq`
(§R2.2, §R7.3), so a cleaning of an earlier use does not make it wait. A
region with a count of 0 can gain live bytes, and then no longer waits
by the second item: a cold region closed before the `MoveBlobs` or
`Index` that names its blobs or parts (§R7.2), or one whose failed
`MoveBlobs` a writer open adopts (below).

A region that waits is freed when §R7.2's conditions hold. Usually these
include the `Index` hold, which ends only at a region change (step 6); a
victim that held parts waits at least for the change that drops its old
parts (step 6); a waiting region that holds a stream's `rows_from` or
`carry` record may wait for many region changes, or never be freed (step
6).

The loop's test compares two sums. The bytes of regions in use are, for
each region in use, the bytes from its start to the end of what is
written in it, except a region that waits: the test counts it at the
bytes of its parts that §R7.1 counts as live, and at nothing when it
holds none. A region that waits because its count is 0 holds no live
part, so it counts at nothing. The live bytes are the sum of the
live-byte counts (§R7.1), a waiting region's included. This exception
is the test's only: `in_use_bytes` (§R7.7) and the bound of §R7.5 count
a waiting region whole. So when the test holds, the regions in use can
still exceed F times the live bytes, by up to what the waiting regions
hold, until they are freed.

Victims are cleaned after a commit's sync, one after another, until the
test holds, no candidate is left, a cleaning stops on a failure
(below), or the next `Index`, as planned (§R3.1), does not fit an empty
region: a *cleaning pass*. In the last case no region change can
complete until the catalog shrinks, and the head region's room is left
to the commits that can shrink it. A pass cleans at most as many victims as
regions were in use at its start: every victim is chosen once in a pass
(it waits, or it is left uncleaned), and a region the pass closes is not
a candidate in it. The writer also stops a pass there, as a guard; the
simulation reports a pass that reaches it as a violation.

To clean a victim:

1. If it is a head region and no `Index` after it is durable, write one.
   A closed head region always has one in a running writer: the base's
   opening `Index`, synced when the base became the base, is after it.
2. Restate its live WAL rows in the head with `CarryRows` (§3.2, one
   operation per stream, `through_ts` at the stream's newest row in the
   victim). §3.2 is unchanged: a carry supersedes every row of the stream
   at or below `through_ts` in an earlier record, wherever that record
   is, so the operation restates every live row of the stream at or below
   `through_ts`, in the victim or in any other region, as the carry does
   in FORMAT-v6 §10.4. Restating only the victim's rows would drop the
   stream's older live rows held in other regions, and a later carry with
   a lower `through_ts` would be refused. Operations are grouped into
   commits of at most 4 MiB, half a region, or what an empty region
   holds beside an `Index` as long as the newest and a marker, whichever
   is least, where streams allow (the *group limit*): without the last,
   carries that each fit would be grouped, beside a large `Index`, into
   a commit that does not. The writer reads one operation at a time and
   commits the group before an operation that would take it past the
   limit, and when the group reaches it, so a cleaning holds at most one
   group and one operation in memory. A group that is refused is
   committed one operation at a time. One
   stream's carry cannot be split, since a second carry of it would
   supersede the first's rows, so one stream's operation is a commit of
   its own when it is larger, up to an empty region's room. A victim
   holding rows of a stream whose carry does not fit even that is not
   cleaned: the `Writer` seals the stream instead (as choice 6 does), and
   `ArchiveMut`, which cannot seal, leaves the region until retention
   frees it. Such regions are outside the bound of §R7.5. Before step 2
   reads a row, the writer checks that the carry of every stream and
   name with live rows in the victim fits (step 4), and refuses the
   victim, with nothing written, if one does not: a stream's size comes
   from the catalog, a name's from the framing and meta of its runs,
   which are read.
3. Copy its live segment blobs (data and caller index), verbatim, into the
   open cold region, in order of `last_ts`, in `Blobs` records of at most
   4 MiB or half a region, whichever is less (one blob alone when larger).
   Sync. Then commit `MoveBlobs` in the head naming each blob's new place.
   The blobs are split over as many `MoveBlobs` as their commits need,
   each of at most the group limit of entries, and of at most 4 MiB or
   half a region of blobs, read before it is written (one blob alone when
   larger); unlike a carry, a move can be split.
4. Restate its live caller rows with `CarryCallerRows` and every
   document revision whose body it holds with `CarryDocument` (§R7.8).
   As in step 2, one name's `CarryCallerRows` cannot be split over
   commits, since a second one would supersede the first's rows: a
   name's live rows at or below `through_ts` must fit one commit, up to
   an empty region's room (§R6.2). If they do not, the victim is refused
   before step 2, with nothing written (step 2), and is not cleaned. The
   operations are grouped into commits under the group limit, as in
   step 2, the caller rows' first and the documents' after them; one
   larger is a commit of its own. A name or document whose operation is
   refused, or whose read fails, is left out of its group and the others
   are still restated; the victim is then left uncleaned after them.
5. Write each part it holds that the newest `Index` names again, as a
   new part of its live entries (§R3.1's rewrite), into the open cold
   region, and sync. The next `Index` (§R4 says when one is written)
   names the new part in place of the old. A part that only an earlier
   `Index` in the base's log names is not written again, nor is a part
   with no live entry: the newest `Index` states its live entries
   elsewhere, or it has none, and a segment stated twice is `Corrupt`
   (§R3.1). An `Index` in the base's log names the old part until the
   next region change, so a victim that held parts is freed only after
   that change (§R7.1, §R7.2's `Index` hold).
6. When those commits are synced, the victim holds nothing live but its
   *old parts* (every part it holds that §R7.1 counts as live, whether
   or not step 5 wrote it again) and a stream's `rows_from` record, if
   it holds one (below). The old parts stop
   counting at the next region change, when the new head's `Index` is
   durable and no `Index` in the base's log names them. The victim is
   freed by §R7.2 and §R7.3 once §R7.2 holds, the `Index` hold
   included: while an `Index` in the base's log names anything in the
   victim, a part or an inline reference, it waits for the next region
   change whose new `Index` does not name it. A victim that held no part
   is named so too in the usual case: the base's opening `Index` names
   every item live at the last region change, and a victim is never the
   base, so its items were written before that `Index` unless it is a
   cold region written to since. Step 1's `Index` names the victim's
   items too, but step 1 writes one only when no `Index` after a head
   victim is durable, which the base's opening `Index` is. Only a
   victim that no `Index` in the base's log names is freed once its
   live count is 0.

   Cleaning does not restate a stream's `rows_from` record (its newest
   `ResetStream`), nor its `carry` record when that record holds no
   live row, and an `Index` names both (§R3). A victim that holds one
   is named by every later `Index` while the stream keeps it, so the
   region change that frees it may never come. A `rows_from` record is
   live (§R7.1), so a victim that holds one keeps a live-byte count
   above 0; a `carry` record that holds no live row is not, so a victim
   that holds such a `carry` record and no `rows_from` record has a
   count of 0 once its old parts are dropped. This draft does not yet
   say what frees such a victim.

   From these commits the victim waits. The loop's test counts it at
   the bytes of its old parts until the region change that drops them,
   and at nothing after that, or from the start if it held no part.
   §R7.5 says what a victim that is never freed leaves in the file.

A call that is refused, because what it would write does not fit or
because what it reads does not match its CRC, leaves the victim
uncleaned for the rest of the pass, and the pass goes on with the next
candidate. A refusal writes nothing of its own call, and the victim's
other items are still moved, by the other calls of the same step and by
the later steps up to step 4, as those of earlier calls may already be.
Step 5 is not done. The victim keeps the items refused and its parts,
and does not wait by the first item of *waits*. The refusals are: a
stream's carry (step 2) or a name's `CarryCallerRows` (step 4) that does
not fit an empty region; a document revision that is not the first with
its uuid (no `CarryDocument` can restate its body); and a row, caller
row, body or blob that does not match its CRC (`Corrupt`), so that damage
is never restated under a fresh CRC. The first two are checked for every
stream, name and revision of the victim before any step, and refuse it
with nothing written; the last is met as each item is read. Later passes
do not choose a refused victim again until the base head region changes:
while nothing changes its cleaning would be refused again, and a
refusal can come after large reads (a row that does not match its CRC,
after the rows before it), which a pass at every commit would repeat.
The victim's own live-byte count is not part of the test. A victim is
at most half live, so what makes a carry too large is mostly rows in
other regions, and retention can remove those, or the item that does
not match its CRC, with the victim's count unchanged. A retry for each
head region costs at most one cleaning's reads for each region's worth
of writes. Until then the region is outside the bound of §R7.5. Whether
each stream's and name's carry fits is checked before the victim's first
row is read, so a stream or name with many regions of live rows costs no
row reads at a pass that meets it. A name's check reads the framing and
meta of the records that hold its runs, each record once for all the
victim's names, and step 4 reads them again, once for each batch of
names whose carries together fit a commit.

A read of a cleaning that fails leaves the victim uncleaned in the same
way, and the pass goes on. Later passes do not choose that victim again
until the base head region changes, so a bad block costs one failed read
per region change and does not stop the cleaning of other regions. Until
then the region is outside the bound of §R7.5.

A region change that a call of a cleaning needs, and that cannot start
with nothing written in the head region (the next `Index` does not fit,
or the file cannot grow), is not owed: the next commit goes to the head
region if it fits there.

A cleaning stops when one of its writes or syncs fails, such as a commit
of step 2 or 4, a `Blobs` record's or the `MoveBlobs` commit's (step 3),
or a part's (step 5). The cleaning pass ends with it. A write that fails
after one of a cleaning's commits synced (the sync marker after it,
§R2.5) leaves the head region as any failed write does; the commit
returned, so the cleaning stops before its next call, which would make
the owed change and go on in a new region, and the pass ends. After the
cleaning's last commit, that cleaning is complete, and its victim waits. The next pass,
after a later commit's sync, may choose the victim again. The victim
keeps the live items that no synced commit of this cleaning has moved,
and does not wait by the first item of *waits*, since steps 2 to 5 are
not all done. A failed commit leaves the head region as any does
(§R6.4). If a `Blobs` write, its sync, or the `MoveBlobs` commit fails,
the open cold region is closed, and the next cleaning opens a new one.
When the `Blobs` write or sync failed, the failed record is never named;
the region is freed when §R7.2's conditions hold, which may be later,
since it can also hold parts and blobs that earlier `MoveBlobs` or
`Index` records name (the `Index` hold), or that the writer is still to
name. When the `MoveBlobs` commit's write or sync failed, the commit may
still be on disk: the writer leaves the head region (§R6.4), and §R7.2
holds the cold region until that region change has completed, its new
`Index` synced, with a `prev_end` that excludes the `MoveBlobs`. Only
then is the cold region free. A writer killed before that leaves the
cold region in place, and the next writer open either adopts the
`MoveBlobs` (its catalog names the cold region) or does not (the
`MoveBlobs` is never named, and the region is freed when §R7.2's
conditions hold).

A part's write or sync that fails is handled as a `Blobs` one: the open
cold region is closed, the failed part is never named, and the region is
freed when §R7.2's conditions hold. A failed part of step 5 stops the
cleaning (above). For a part written for an `Index` under §R3.1, that
`Index` is not written; before the writer next writes it, it writes the
parts it needs again (below), into a new cold region (a region change
is retried as §R6.3 says).

When a cleaning stops, the blobs and parts it synced that no committed
`MoveBlobs` names are no longer still to name (§R7.2). The same holds,
when a part written for an `Index` under §R3.1 fails, for the other
parts written for that attempt at the `Index`. These copies are dead
bytes: a later cleaning, or the next attempt, writes what it needs
again. The new parts of victims already cleaned are not affected: the
next `Index` names them, or drops them as §R3.1 says. A header or
`Index` retry whose parts did not fail keeps its parts (§R6.3).

A cleaning's failures never stop the writer: the caller's commits may
all be succeeding, and a pass that spends the cap (§R6.3, "The cap")
would take down a writer that works. The regions left and the positions
held while a pass runs, the frees at its end included, are counted as
the cap counts them, but in a count of their own; the cap's count holds
the others, and only it stops the writer. A failure goes to the count
of whatever runs when it happens: a change that a cleaning's failure
left owed is made by the caller's next commit, and that commit's
failures are the caller's. No pass starts while the cleaning count holds
more than max(2, a quarter of the regions in use) within one hour, so
in an hour cleaning consumes at most that many plus those of the one
pass that took it past the limit. One pass consumes at most two regions
or positions. What ends it is a failed write or sync of a cleaning's
own calls (above), or any failure that leaves a change owed, and that
failure takes at most the open cold region or a position held for a
header (a cold region's, or a head region's when a carry needs a region
change), and the head region, which a failed sync or marker leaves. A
failure in the frees that a region change makes inside the pass (the
full sync before them, a tombstone, or the full sync after them, §R7.3)
does not end it: the position being freed is free either way, not
punched when its tombstone's write or the sync after it failed, and no
other region is consumed, unless the failed sync leaves the head region
because that region held bytes written after its last record whose sync
returned. A change is then owed, and the cleaning stops before its next
call. A pass whose failure left a change owed frees nothing; the frees
at the end of any other pass take at most the head region, when their
full sync fails. With the cap's own limit, the regions failures consume in
an hour are bounded by the two together. After a pass that ended on a
failure, on a handle that has met `ENOSPC` or in a pass that met a
failed growth of the file, whatever its error (a file size limit, say),
no pass starts until the base head region changes: each pass would fail
again.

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

Bound on allocated bytes, at the end of a cleaning pass that did not
stop on a failure (§R7.4). Take the closed regions (§R7.4) that were in
use when the pass began, that do not wait, that no step left uncleaned
and whose cleaning was not refused (§R7.4), and that hold no blob or
part the writer is still to name (§R7.2). If the pass ended because the
loop's test holds, they hold at most F times the live bytes, since the
test counts each of them whole. If it ended because no candidate is
left, the live bytes of each are more than half of what is written in
it, or more than half of its room (§R7.4). Count each at what is written
in it or at its room, whichever is less: together they come to at most 2
times the live bytes. Either way they come to at most max(F, 2) times
the live bytes: 2 times at F = 1.2. What is written in a head region
can exceed its room by its `Index` and its header block, which are not
in this count. A pass that ended because the next `Index` does not fit
has no bound. Between passes, and after one
that stopped on a failure, they can hold more.

Allocated bytes at that point are at most that, plus the head and the
open cold region (the head's zeros ahead included), plus, whole, the
regions that wait, the closed regions that hold a blob or part the
writer is still to name, and the regions the pass itself closed, plus a
header block per region in use and a
tombstone block per free region (§R7.3). Outside this count are the
regions a refused cleaning leaves (§R7.4), the positions held for a change (§R6.3, "Held
positions"), and what stays allocated because a punch failed (§R7.3,
§R6.3 step 4, §R6.5), was withheld after `ENOSPC` (§R7.6), or was not
reached before the writer was killed (§R12).

The regions a pass closes are a term of their own. They hold what the
pass copied, live when it was copied, and what commits between its
victims wrote; they are not candidates in that pass (§R7.4), so no
half-live argument covers them, and a small region can be half live or
less with nothing dead in it, its header block and `Index` counted among
its bytes. The next pass counts them as it counts any closed region.

The waiting regions are a term of their own. The loop's test counts them
only at their live parts' bytes, so F does not bound them: when the test
holds, the regions in use can still exceed F times the live bytes, by up
to what the waiting regions hold. A region that §R7.2's `Index` hold
keeps is freed at the first region change whose new `Index` does not
name it, if §R7.2's other conditions hold by then. Some wait for many
region changes, or are never freed. Among them (§R7.4 step 6), a waiting
region that holds a `rows_from` or `carry` record stays allocated whole
for as long as its stream keeps the record: a victim, or a region with a
live-byte count of 0, which can hold a `carry` record that holds no live
row. Such regions are at most as many as those records, and a stream has
at most one of each (FORMAT-v6 §4.1's `Streams`). How many regions a
cleaning pass leaves waiting is not bounded here. F sets where below
that bound the file settles: in the model, at the default 8 MiB and F =
1.2, 1.18 times the live bytes at 4 hours with the zeros counted. That
model frees a region as soon as nothing in it is live; it has no `Index`
hold, so regions waiting for a region change are not in the figure, and
how far the hold raises it is not measured.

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
  (§R7.3); not punching also stops making such blocks. It still writes
  tombstones: a tombstone overwrites an allocated block, which needs no
  allocation except on a copy-on-write filesystem; one whose write or
  sync fails leaves its region unpunched and free (§R7.3);
- a failed zeros write does not fail the commit; it is retried by the next
  commit that needs it;
- if the volume stays full, the writer stops with the error at whichever
  limit it reaches first: the regions left after failures and the
  positions held (§R6.3, "The cap"; §R6.4:
  more than max(2, a quarter of the regions in use) within an hour), or
  the dropped-tick limit (`MAX_CONSECUTIVE_DROPPED_TICKS`). On APFS,
  where a region change can succeed and the next commit's sync then
  fail, the first is usually the one reached. A header retry under
  `ENOSPC` moves as any header retry does, and the position it leaves is
  held and counted; it takes an unpunched free region where step 1's
  rule allows one.

**A change stuck on a full volume.** A writer that took an unpunched
free region under `ENOSPC` and died during the change leaves a change in
progress there. A writer open completes it at another position (§R6.4
step 1), never in place, and on a full volume every other position may
need an allocation: a punched free region needs blocks for the `Index`,
growth extends the file, and a region whose tombstone failed may still
have a header that checks (once the tombstone's dropped page is
evicted, §R7.3), which the open does not take. The open frees no region
until the change completes, so it cannot make room inside the file
either. The file then stays stuck:

- **The writer.** The writer open writes its header into a punched free
  region, whose header block is allocated, so the header can succeed;
  its `Index` then fails with `ENOSPC`. The open returns a writer whose
  every commit fails with that error while the change cannot complete;
  it stops at the dropped-tick limit or at the cap, as above. Every
  later writer open does the same, and each takes and holds one more
  region, until space is freed. No commit succeeds meanwhile.
- **Readers** are not affected. An open takes the base to the
  in-progress header's `prev_end` (§R5 step 3), which holds every
  acknowledged commit, and a view refreshes with nothing new.
- **An operator** sees the writer fail with `ENOSPC` and stop, on a
  volume that is full, as with any full volume, and again at every
  writer open. What `space_stats` (§R7.7) reports for held positions is
  not yet defined.
- **Recovery.** Free space on the volume outside the file, or grow the
  volume. A writer that has not stopped completes the change at its
  next commit's retry; otherwise the next writer open does. Either then
  frees the held positions and any region that the change waited on.
  Nothing in the file needs repair.

Completing in place would need no allocation here, but round 8 showed
that a writer open cannot tell whether the in-progress header is durable
(§R6.4 step 1, "Why not at the same position"), so this draft accepts
the stuck file on a full volume rather than write over that header.

**A writer stuck by the `Index` hold.** A live writer can be stuck with
no change in progress. When its head region is full, no region is free
and growing the file fails with `ENOSPC`, the region change cannot
start. The regions that only §R7.2's `Index` hold keeps (cleaning's
victims and regions retention emptied, for example) are not freed: the
hold ends only at a region change, and that change is the one that
needs a region. Every commit fails, and the writer stops at
the dropped-tick limit, as above. A writer open frees no such region
either, since it keeps every region an `Index` in the base's log names
(§R6.4), and after an unclean end its own region change (§R6.4 step 3)
needs a region as well. Recovery is as above: free space on the volume
outside the file, or grow it; the next region change then completes and
ends the hold, and the regions it kept are freed.

### R7.7 `space_stats`

§10.7's report changes: `punched_bytes`, `punchable_bytes`, `rebases` and
the carry fields go; added are `region_bytes`, `regions_in_file`,
`regions_in_use`, `live_bytes`, `in_use_bytes`, `cleanings`,
`bytes_cleaned`, `regions_abandoned`, `punch_failed`. A reader handle
reports the same from its view (rezolus's tests and status read a reader).

`cleanings` counts the victims this handle cleaned (steps 2 to 6
complete); `bytes_cleaned` the live bytes its cleanings moved out of
their victims, each victim's live-byte count when chosen less its count
after, for a cleaning that stopped or was refused as well. The writer
also reports `held_positions` (§R6.3), and the closed regions outside
the bound of §R7.5 by kind: `regions_waiting` (§R7.4, *waits*),
`regions_uncleanable` (a refused cleaning, or a read of a cleaning
that failed, under the present base head region), and
`regions_with_stream_records` (a region holding a
stream's `rows_from` record, or its `carry` record with no live row,
which cleaning does not restate, §R7.4 step 6).

`in_use_bytes` is the sum, over the regions in use, of the bytes from
each region's start to the end of what is written in it (for a head
region, the end of its log). A region that waits (§R7.4) is in use until
it is freed, and counts whole: `in_use_bytes` does not take the
exception of §R7.4's loop test, which counts it only at its live parts'
bytes. So `in_use_bytes` can exceed F times `live_bytes` when the loop's
test holds.

### R7.8 New operations

| code | operation | fields | effect |
|---|---|---|---|
| 0x90 | `MoveBlobs` | `u32 count, count × (u32 source_id, u32 stream_id, u64 seq, u8 which, ref to)` | moves a segment's data (`which` 0) or caller index (1) to `to`; the old copy stops counting |
| 0x91 | `CarryCallerRows` | `u32 source_id, str name, i64 through_ts, u32 count, count × (i64 ts, blob row)` | restates the name's live caller rows at or below `through_ts`; copies in earlier records stop counting |
| 0x92 | `CarryDocument` | `str uuid, blob body` | restates a revision's body; the revision keeps its id and fields |

High-bit codes, so a build without them refuses the archive (§3.2's rule);
under bit 0 every older build has already refused it at the header. A
file in the linear layout never holds them: its decoder refuses each as
it refuses any unknown operation with the high bit set.

`to`, in `MoveBlobs`, is a `ref` (§R3): the `seq` of the cold region that
holds the copy, then the copy's file offset, length and CRC. What each
operation does, and what a reader does with one whose fields do not hold:

- **`MoveBlobs`.** For each entry in order, the segment's data (`which`
  0) or caller index (1) is read from `to` from then on; nothing else of
  the segment changes, and the segment keeps its place in an `Index`
  part, where the next `Index` sets its `dead` bit and states it inline
  (§R3.1). Damage (`Corrupt`): a segment, stream or source that does not
  exist; a `which` other than 0 or 1; a `which` of 1 for a segment
  without a caller index; a `to` whose length or CRC is not the moved
  blob's (a copy is verbatim); a `to` that does not lie inside a region's
  records (before the regions, in a header block, or past the region's
  end); and a `to` whose `seq` the header vector holds at another
  position, or in a region that is not cold. A `to` whose `seq` no header
  holds is not damage by itself: the cold region may have been freed
  since, after the segment was dropped, since §R7.2 keeps a region for an
  `Index` that names it and not for a commit. An open that ends with such
  a `to` still read by a segment of its catalog is damage (§R5 step 5:
  every `ref` of the catalog the log ends with resolves), and a refresh
  that meets one opens again (§R8.3).
- **`CarryCallerRows`.** Each run of the name in an earlier record stops
  being read at or below `through_ts`: its clip (FORMAT-v6 §3.2's
  `DropCallerRows` rule) is raised to `through_ts + 1`, and a run with
  nothing above `through_ts` is dropped (every run, at `through_ts` =
  `i64::MAX`). A run of the same record, before the operation, is not
  touched. The carried rows are then a run of their own, of this record,
  with no clip. A carried row must be one a run of an earlier record
  reads, at a `ts` within the run's first and last and at or above its
  clip, and at or below `through_ts`; any other is damage. (A reader holds
  a run's bounds and count, not its rows, so a row that merely lies in
  such a run's range passes.) A name with no run and no row carried is a
  no-op; a source that does not exist is damage.
- **`CarryDocument`.** The first revision with `uuid`, the one a read by
  uuid finds, reads its body from this record from then on; its id, kind,
  name, schema, `created_wall_ns` and `supersedes` are unchanged. Damage:
  no revision with `uuid`, a revision that is a deletion, and a body whose
  length or CRC is not the revision's.

Each damage case above is what a writer never writes: it composes each
operation against the catalog it holds, and an open applies the same log
to the same catalog. A `seq` that a `MoveBlobs` names is not issued
again while the log that holds it is the base's: a writer open's next
`seq` is above every `seq` a `MoveBlobs` in the base's log names (§R8.3),
so a header that a power loss tore at the freed region's position cannot
lead the open to give that `seq` to a region of another role or
position. So no crash makes a well-formed operation fail these checks.
The one exception is the freed region of a `MoveBlobs` `to`, above,
which is why that case is not damage.

**The writer's calls.** The region writer has a crate-private call for
each operation (§R7.4 steps 3 and 4). `MoveBlobs` reads each blob and checks its
CRC, writes the blobs in order into the open cold region as `Blobs`
records of at most 4 MiB or half a region, whichever is less (one blob
alone when larger), opening a cold region when none is open or a record
does not fit, syncs, then commits the `MoveBlobs`. A blob that does not
exist, or that does not fit an empty cold region, is refused before
anything is written, and so is a list whose commit would not fit an
empty region (§R6.2): refused after its blobs were written, each retry
would leave more dead copies in cold regions. The carries read what they restate from the file,
check each caller row and body against its CRC, and commit it; one that
does not match is refused (`Corrupt`) with nothing committed, since
restated under a fresh CRC it would read as sound from then on. Failures are §R7.4's: a failed `Blobs` write or sync
closes the open cold region, and its records are never named; a failed
commit closes it too, and §R7.2 holds the cold regions the `MoveBlobs`
names until the region change that excludes it has completed.

## R8. Reading

### R8.1 Views

A view is §12.1's: a catalog as of one record. In a region file it also
holds the header vector its open or last rebuild read, the `seq`s `v`
and `h` of §R8.2, and, when that vector holds a value whose `head_seq` is
above `h`, a *bound*: the highest such `head_seq`, `b`, with the position
and the `(seq, nonce)` of one value that carries it (§R8.2, "A head that
failed, and the bound").

**A synced view's cut.** When the last record a synced view would take
is a commit with operations that §R2.5 does not show synced, the view
leaves it out: it opens again (§R5) with the log of the region that
holds the commit cut at the commit's start. The cut is the start of a
record the reader read, so the cut log ends at the cut, or 64 bytes
before it at a lost marker (§2.4) after the log's last record: nothing
checks in those 64 bytes, and the log's last record and the record at
the cut, the commit left out, are the two sides of a lost marker. The
forward read cannot step over that marker itself, since the lost-marker
rule needs the record after the span, and that record lies at the cut,
outside the log it reads. A cut log that ends anywhere else is damage
(`Corrupt`). A synced view cut at a lost marker ends before that
marker, and `verify` of it does not report it. `verify` of a view reads
the log cut at the view's end by the same rule: when the view's last
record is a marker that is lost later, and a commit follows it, `verify`
reports it as `LostSyncMarker`. Either cut, when it lies in another
region than the base, or past the `prev_end` the base is read to, does not apply: the
base's log ends where §R2.4 says.

### R8.2 Refresh

A view holds `v`, the `seq` of its head region, and `h`. If the view's
open found a change in progress (§R5 step 3), `h` is the in-progress
header's `seq`. The view's head is then the base, the view holds the
base's log only to that header's `prev_end`, and it records that
header's position and `nonce`. Otherwise `h` is `v`.

Round 5 defined `h` as the highest `head_seq` in the header vector, and
said that this was `v` or the in-progress header's `seq`. The two
differ when a header or tombstone outlives an earlier head header in
the page cache: the head header's page was dropped and evicted, and the
later write was not. The higher value then comes from a head header
that never became durable. A later writer can issue that `seq` again
(§R8.3), and its heads' `head_seq` would not be above such an `h`. `h`
is now taken only from the head headers the view holds. A value whose
`head_seq` is above it then opens the view again (step 4), at each
refresh, until the writer's next head has a higher `seq`. That is the
writer's retried change, or, if it died, the change a writer open makes
at once after an unclean end (§R6.4 step 3).

1. Read the view's head region header. If its `seq` or `nonce` changed,
   or it does not check, the region was freed or reused under the view:
   open again (§R5). A mixed read (§R2.8) opens again as well, which is
   conservative.
2. Read forward from the view's last record, comparing its tail as §12.1
   does. When `h` is above `v`, stop at the in-progress header's
   `prev_end`, and drop a marker past it (§R2.5). An `Index` met here
   names parts: read those the view has not read (§R3.1), and add their
   regions to the view's header vector as §R8.3 says.
3. The probe, whatever step 2 found: read the file's length, then the
   header of every position it holds whole, once each. A read that does
   not check, and whose bytes differ from the view's vector at that
   position, overlapped a write (§R2.8). For a position beyond the
   vector's length the vector's bytes are zeros. Read such a block
   again, up to three times, until a read checks or equals the vector's
   bytes. If none does, open again (§R5). The value the probe takes at a
   position is its last read. A header with a `role` above 2 is refused
   (§R2.2).
4. Open again (§R5) if:
   - a value the probe took has `head_seq` above `h`: the writer has
     written a head region header since the view's vector was read.
     When the view holds a bound (§R8.1, "A head that failed, and the
     bound", below) and the probe took, at the bound's position, the
     value the bound was recorded with, the comparison is with the
     bound `b` in place of `h`.
     This covers a later head whose `Index` checks, and a later head
     that names the view's region and excludes a commit the view holds.
     When `h` is `v`, it also covers the view's own region freed or
     reused. A region is freed only after a later head's change has
     completed, and its tombstone carries that head's `seq` or a higher
     one, above `v`. When `h` is above `v`, the base is freed only after
     the in-progress change completes, and the tombstone's `head_seq`
     can be `h` itself, which is not above `h`. The next bullet and
     step 1 then find the base's header changed. Round 5 claimed this
     bullet alone covered the view's own region freed, which is not so
     when `h` is above `v`;
   - a header the view holds is gone. Either the value the probe took at
     the view's head position, or, when `h` is above `v`, at the
     in-progress header's position, is not that header (another `seq`
     or `nonce`, or a block that does not check). Or the probe took, at
     any position, a header or tombstone with `seq` `v` or `h` and
     another `nonce`.
     The header was overwritten by the writer, or dropped and evicted
     (§R2.7), and its `seq` may have been issued again (§R8.3). Round 5
     looked for the in-progress header only through its `Index`, at its
     position, and so missed a `seq` issued again elsewhere ("A `seq`
     issued again", below). Step 1 reads the view's head before the
     probe, so this bullet also covers a head that changes after step
     1;
   - `h` is above `v`, and, after the probe, the in-progress change has
     completed or its header is gone. Read the in-progress header's
     `Index` first, then that position's header **again, after** the
     `Index`. Open again if the `Index` checks, or if the header read
     after it is not the in-progress header: another `seq` or `nonce`,
     or a block that does not check. Rounds 5 and 6 read the `Index`
     alone, which a free of the in-progress region defeats ("The
     in-progress change", below); reading the header before the `Index`
     is defeated the same way.
5. Read again, in one read, the view's last record and every record step
   2 found. If any no longer checks, open again. A failed commit's pages
   can be dropped (§7), and a dropped page, once evicted, does not come
   back, so a record that still checks after the probe checked
   throughout the probe. (Round 4 said "at the instant the probe's two
   passes agree on"; two equal passes are no instant, and the re-read
   does not need one.)
6. Present the records step 2 found, and take the probe's values into the
   view's header vector; none has `head_seq` above `h`, or above `b`
   while the bound applies. The view keeps its bound while the probe
   took the bound's value at its position, and drops it otherwise.

**Why one pass is enough** (argued; the TLA+ model's round 3 supports it
with atomic header reads, and its round 4 with mixed reads, "The
evidence, condition by condition" below; the journal entry's "For the
model" lists what is still to check).
Three facts:

- **A position's durable value only increases** (§R2.7). Every write to
  a header block carries a higher `seq`, and nothing punches the block.
  A power loss can tear a write, but no view outlives one.
- **A value the probe takes is the position's durable value at the
  probe's start, or a value written after that.** The page cache holds
  the block's last write (pending, synced, or dropped after a failed
  sync) or nothing, in which case the read returns the disk's. A write
  is never below the durable value it can fall back to. A read that
  overlaps a write is taken only if it checks or equals the vector's
  bytes (step 3, §R2.8). A read that checks is a value the block held,
  except with probability 2^-32 per mixed read. A read equal to the
  vector's bytes is the block as the vector read it, except by a chance
  of about 2^-64 when a header was written there since, because every
  write since checks.
- **Every header and tombstone written after a head header whose sync
  returned has a `head_seq` of at least that head's `seq`.** The writer
  that wrote the head holds it in memory. A later writer starts from
  the highest `head_seq` in its open's vector (§R2.7). The synced
  head's position contributes to that vector at the head's value or a
  later one, by the first fact. That open holds the lock, so no write
  overlaps its reads. Round 5 stated this fact for every head header.
  It does not hold for one whose sync failed: once that header's page
  is dropped and evicted, the next writer can issue its `seq` again,
  with headers whose `head_seq` is below it (§R8.3).

So when a head region header with a `seq` above `h` was synced before
the probe began, the probe takes, at its position, that header or a
later value, either with `head_seq` above `h`, and the refresh opens
again. If the reads there stay mixed, the refresh opens again anyway.
Unlike two equal passes, this does not depend on any position holding
still while the writer moves. Every change that completes synced its
header before its `Index`, so:

- a refresh never presents a commit that a change whose header was
  synced before the probe began has excluded (ring finding B5; the
  model's `ViewsNoExcluded`);
- a refresh never presents a view older than the newest head whose
  header was synced before the probe began.

Both hold with mixed reads and with a `seq` issued again, by the two
paragraphs that follow.

**A read that overlaps a write** (round 6). Round 5 took every read
that did not check as a free region. On ext4 a read can overlap the
write it reads (§R2.8). The round-6 review's trace, on round-5 rules,
uses positions D < B < A, and V, the view's head region:

1. A commit X in V fails its sync and survives. H2 at A names V, is
   synced, and its change completes before the probe.
2. The probe reads D, then B, which is free.
3. The writer writes H3 at B (naming A), cleans A, and writes A's
   tombstone while the probe reads A. The read is mixed and does not
   check.
4. The probe reads V, unchanged.

No value read has `head_seq` above `h`, so step 6 presents X. A change
synced before the probe began excluded X, against the first claim
above (`ViewsNoExcluded`). Under step 3, the read of A does not check and
differs from the vector's bytes there. If the vector held a value that
checks at A, that is trivial. If A was beyond the vector's length, or
held a torn block, the bytes differ because the mix carries bytes of
two fresh nonces. The probe reads A again. The tombstone, or any later
value, has `head_seq` at least H3's `seq`, above `h`, and the refresh
opens again.

The review suggested reading again only where the vector held a header
that checks. That misses A when the vector held zeros or a torn block
there, and H2 was written since: A was a growth position, or held a
torn header, when the view's vector was read. Comparing bytes covers
both cases. Mixed reads elsewhere are conservative (§R2.8).

The model's round 4 (its own PR) found that this trace cannot occur as
drawn, and that its hazard can. §R6.3 step 1 takes the lowest free
position (`ENOSPC`'s preference for an unpunched one aside, §R6.4 step
1), so
for H3 to go to B, below A, B must have been freed after A's header was
written; B's tombstone then carries `head_seq` at least H2's `seq`,
above `h`, and the probe's read of B opens again. The same hazard
arises with the later head beyond the probe's length read (its
`ShapeMix`, three positions):

1. The view is region 0's log, opened when the file had one region.
2. A commit X fails and survives the change into position 1, A, a
   growth position when the view's vector was read.
3. A refresh's forward read finds X. The probe reads the length, which
   holds two positions.
4. The writer grows the file, changes into position 2, and writes A's
   tombstone while the probe reads A. The read is mixed.

Round 5's probe takes the mix as free and fails (`reg_r6_mixed_asis`,
`ViewsCurrent`, depth 33; `ViewsNoExcluded` alone, depth 35). The
review's narrower rule fails the same way, since the vector held zeros
at A (`reg_r6_mut_hdronly`). Step 3's byte comparison passes
(`reg_r6_mixed`, 78,957 distinct states, depth 155).

**A `seq` issued again** (round 6). §R8.3 concedes that a `seq` can be
issued twice. The round-6 review's path, with no power loss:

1. Header H(s) at P fails its sync. Its page is dropped but still
   visible.
2. A reader opens and finds a change in progress, so `h` = s.
3. The writer dies, and the page is evicted.
4. The next writer's open does not see `s`, and issues `s` again, with
   a new nonce, at another position L.
5. That writer completes the change and commits.

No value has `head_seq` above `h`, and round 5's second bullet looked
for the `Index` of the header with `seq` `h` at P, where it never
appears. The view stays stale, which breaks `ViewsSound`.

Under step 4's second bullet the view has recorded H(s)'s position and
nonce. A probe that begins after L's header is synced takes P's value
after the eviction: the eviction came before the next writer's open,
which came before L's header. That value is not H(s), and the refresh
opens again. A probe that overlaps these steps, reading P before the
eviction and L after the reissue, finds `s` with another nonce, and
opens again. The same argument covers any head the view holds whose
page is dropped. A later writer issues a head `seq` at or below `h` only
if its open did not see the view's head or in-progress header, so that
header was evicted before the issue. The probe, which began after the
issued head was synced, then takes at that position something other
than the header, and step 4's second bullet opens again.

When no header or tombstone page is dropped, more holds. The writer
extends the file before it writes a new region's header, so every header
visible at the probe's length read lies within that length, and the pass
reads its position later, at a value at or above it. If no value has
`head_seq` above `h`, the view's head was the newest head at the length
read, with no change beyond `h` in progress. When `h` is above `v`, step
4's third bullet adds that the change in progress had not completed when
the probe began ("The in-progress change", below; round 6 missed this).
The view's log then held every record the view presents (step 5): the
view is the log at that instant, the model's `ViewsSound`. With a bound,
"above `h`" reads "above `b`" ("A head that failed, and the bound").
That is why the length is read once, before the pass, where round 4 read
it again after its first pass (the model's `reg_probe_nolen2` needs the
second read under two passes on punched headers; on monotone headers it
has nothing to add: the model's `reg_tomb_nolen2` passes with one length
read). A dropped header page, once evicted, can hide a head header that
was visible at the length read. That header's sync failed, so its change
never completed at its position; the writer retries it at another
position, holding the first, and so does a writer open (§R6.3, §R6.4
step 1). The refresh may then present a commit that the retried change
excludes once it completes, which is the case of the next paragraph. A
dropped tombstone hides only a free region, whose freeing followed a
head change already synced. The model (its own PR) reasons the same way
about a dropped header, "an evicted header was never synced, so no
completed change is lost with it". With dropped header and tombstone
pages, no unshaped run has finished: the model's round 5 finished runs
with `PageDrop` only under `ShapeHSB` (`reg_r6_hsb`,
`reg_r6_hsb_crash`), at two positions (the reissue set), or with no
readers (`reg_r6_hold_open`). Round 6 adds `reg_r6_move2_r3`, which
finished with dropped pages under `ShapeMove`. The model's round 4, on
round 6's and 7's rules with mixed reads, stopped three runs at their
time caps with no violation: `reg_r6_drophdr` at depth 36,
`reg_r6_ipdrop` (a kill, a writer open, failed syncs and dropped pages)
at depth 54, and `reg_tomb_faults` (round 3's rules, with failed punches
as well) at depth 38. Round 3 stopped the last two at depths 37 and 30.
This draft claims only that: checked to those depths, and stopped. It
does not claim `ViewsSound` with dropped header pages.

A refresh can still present a commit that the writer excludes later,
when its probe runs before the writer has synced the excluding header,
as a plain view presents a commit whose sync has not returned (§12.1);
the next refresh then finds the header and opens again.

**The in-progress change** (round 7). The TLA+ model of this layout
(its own PR, round 3) found that step 4's in-progress check, as round 6
wrote it (the in-progress header's `Index` read alone, after the probe),
can be defeated by a live writer with no crash:

1. A view's open finds head header H2, at position 1, in progress. So
   `h` = 2, and the view holds region 0's log to H2's `prev_end`.
2. H2's `Index` is synced, so the change completes. Commit C is written
   and synced in region 1. Then a refresh starts.
3. The probe reads the file's length, which holds positions 0 and 1.
4. The writer grows the file, writes H3 at position 2, and completes
   that change.
5. The probe reads position 1, which still holds H2.
6. The writer frees region 1: its tombstone, a sync, and a punch of the
   rest.
7. The refresh reads H2's `Index`. It has been punched, so it does not
   check.
8. No value the probe took has `head_seq` above 2. The refresh presents
   region 0's log without C, an acknowledged commit. The file's log held
   C from before the refresh began.

That fails the model's `ViewsSound` (a live-writer variant, at depth
45), and, with a kill and a writer open making the change, `ViewsCurrent`
(`reg_tomb_asis_iphdr`). Round 6's rules do not catch it. The probe
took H0 at position 0 and H2 at position 1, each the header the view
holds, and no `seq` 0 or 2 with another nonce. H3 lies beyond the one
length read, so step 3's re-read never reaches it.

Step 4's third bullet now reads the header again after the `Index`. Let
the `Index` read be at instant t1 and the header read at t2, after t1.

- **If the change completed before the probe began,** the refresh opens
  again. The `Index`'s sync returned, so it is in place until the
  region is freed, and a free writes and syncs the tombstone before it
  punches (§R7.3). So either the `Index` checks at t1, or the tombstone
  was written before t1, and the read at t2 returns it or a later value
  (§R2.7), not H2.
- **If not,** the log at the probe's start was the base to H2's
  `prev_end`, which is what the view holds. No commit is written while a
  change is in progress (§R6.3), and a later change starts only from a
  completed base. A change retried at another position, after a failed
  header write or sync or after `ENOSPC`, or completed there by a writer
  open (§R6.4 step 1), has a `seq` above
  `h`: if its header was synced before the probe began, the first bullet
  finds it.

**The order matters.** With the header read first, at t0 before t1, the
writer can write the tombstone and punch between t0 and t1: the header
read returns H2, the `Index` read finds it punched, and both pass. That
is the schedule above, with steps 5 and 6 around the two reads. The
model's fix (`FixIPHdr`) reads the header after the `Index`; with it,
`reg_tomb_crash` and the live variant pass (58,946 distinct states,
depth 92 for the live variant). The model's review found that reading
the header before the `Index` still fails.

How it composes with §R2.8:

- The header read again is compared with the in-progress header the
  view holds, which checks, so by `seq` and `nonce`; its bytes do not
  enter. A read that does not check is not that header, and the refresh
  opens again. Unlike step 3, it is not read again first. A write to
  that block is a tombstone, after the change completed (§R6.3, "Held
  positions"). No retry writes there (round 9): a change whose header
  was synced is retried from its `Index`, one whose header's write or
  sync failed is retried at another position, and a writer open
  completes it elsewhere. The answer the tombstone gives once its write
  completes is also "open again". A mix that checks and
  carries H2's `seq` and `nonce` is a chance of 2^-32 (§R2.8).
- A mixed read of the `Index` does not check, except by the same
  chance (§R2.8, "Records"), so it falls through to the header read. A
  read that overlaps the punch follows the tombstone's sync, so the
  header read finds the tombstone.

The same re-read covers two more cases:

- **The in-progress header dropped and evicted** (the model's
  `reg_tomb_asis_drophdr`): its sync failed, its page was dropped, and
  it was evicted after the open. When the eviction comes before the
  probe reads that position, round 6's second bullet catches it. When it
  comes after that read and before the re-read, only the re-read does.
  After the re-read, H2 was visible at t1, the file then held a change in
  progress, and the view is its log. The model found no violation with
  round 6's rules on the drophdr trace through depth 28, none with
  `FixIPHdr` in `reg_tomb_ipdrop` (stopped at depth 37), and, in its
  round 4 with round 7's re-read, none in `reg_r6_drophdr` or
  `reg_r6_ipdrop` (stopped at depths 36 and 54).
- **A `seq` issued again with `head_seq` equal to `h`.** A writer that
  reissues `s` = `h` did not see H(s) at its open, so H(s) was evicted
  first. Its new head has `head_seq` `s`, which is not above `h`, so the
  first bullet misses it. The re-read finds the in-progress position no
  longer holding H(s), wherever the new head lands, and round 6's
  second bullet finds `s` with another nonce when the probe reads the new
  head. The model's round 4 (its own PR) reaches a reissued `seq` that a
  view holds, at the in-progress position (`reg_r6_reissue_reach`), and
  passes with round 7's re-read alone, with the second bullet's
  position check alone, and with both (`reg_r6_reissue`); with neither
  it fails `ViewsSound` (`reg_r6_reissue_asis`, a 38-state trace). Its round 5
  re-runs the set with the moved retry and finds the same
  (`reg_r6_reissue`, 2,404,936 distinct states, depth 213). The second
  bullet's other check, a `seq` `v` or `h` with another nonce at any
  position, never decides a refresh in any of its traces: alone it
  fails (`reg_r6_reissue_b`, a 40-state trace). The case it is for, a reissue at
  another position, now arises without `ENOSPC`: a retry that moves
  (§R6.3) and is torn, or whose page is dropped and evicted, lets its
  `seq` be issued again at a third position. The model's reissue
  configs have two positions, where a moved retry has nowhere to go, so
  they do not reach it. The check is kept on argument only, and "For
  the model" in the journal entry asks for a reissue config with three
  positions or more.

**A head that failed, and the bound** (round 7). The round-6 review
found a file in which every refresh opens again, indefinitely:

1. A head header H(s) fails its sync.
2. A cold header or a tombstone X written after it, with `head_seq` s,
   becomes durable at a later sync.
3. H(s)'s page is dropped and evicted.
4. The writer stops before it retries the change, and no writer opens
   the file again.

The newest head is then `v`, below `s`, and no change is in progress, so
every view has `h` = `v`. Every probe takes X, with `head_seq` above
`h`, and opens again, and every open reads the same vector and the same
`h`. Without the bound, each refresh would cost an open for as long as
the file stays so.

The bound (§R8.1) answers it. An open whose vector holds a value with
`head_seq` above `h` records the highest such `head_seq` as `b`, with the
position and `(seq, nonce)` of one value X that carries it. The first
bullet of step 4 compares with `b` while the probe takes X at that
position, compared by `seq` and `nonce`, as the view's head is in the
second bullet. One reopen at most, then none while X stays.

Why it is safe: the first bullet must still find every head synced
before the probe began whose `seq` is above `h`. Such a head has a
`seq` above `b`:

- The head H(b) that X's `head_seq` names never completed. If it had,
  it or a later completed head would be in the open's vector (the
  newest head is never freed), and `h` would be at least `b`. Its
  header was never seen as a change in progress either, or `h` would
  be at least `b`.
- A writer that read X at its open, or wrote X, issues every later
  `seq` above X's, which is above `b`, since X was written after H(b)
  under the file's one counter. That holds of every header block the
  writer writes, including a retry (rounds 8 and 9): a retry after a
  failed header write or sync writes a new header with the next `seq`,
  at another position; a retry after a failed `Index` sync writes no
  header; a writer open completes a change in progress with a new header
  at another position. A position a retry leaves is held, and its next
  write is a tombstone with a higher `seq` still (§R6.3). No header is ever
  written again with a `seq` it carried before, so a head the writer
  writes after reading X is never H(b) itself, with its old `seq`. That
  is what the model's `FixRetrySame`, done as a real writer would do it,
  breaks: it writes H3 again with `seq` 3, equal to the bound
  (§R6.3; `reg_r6_hsb_mem`, `ViewsCurrent`, a 41-state trace).
- A later writer whose open did not read X opened after X left its
  position.
  X leaves only for a higher value, which also has a `seq` above `b`, or
  when its page is evicted after a failed sync. The probe took X there,
  so that eviction, that writer's open and every head it writes come
  after the probe's read of X, after the probe began.
- A head synced before the probe began stays readable: a header whose
  sync returned is on disk, so an eviction of its page reads the same
  bytes, and its position's value only increases (§R2.7): what is
  written over it later is a tombstone or a later use's header, with a
  `head_seq` at least its `seq`. Round 8 made this so for a change's
  own header whose sync returned, and round 9 for one whose own sync
  failed and which a later sync made durable: no retry writes over
  either (§R6.3). The probe therefore takes it, or a later value, at its
  position.

The bound is not used by the third bullet, which compares the
in-progress header by identity, so it does not reopen the hole above.
A probe that takes something other than X at the bound's position falls
back to `h`, which is the round-6 rule.

**The evidence, condition by condition.** Under round 4's probe, on
punched header blocks, in the TLA+ model of this layout (its own PR,
provisional):

- the second pass (`reg_probe_onepass`), the length read again
  (`reg_probe_nolen2`) and a later head's header read again after its
  `Index` (`reg_probe_noidxhdr`) each have a committed counterexample,
  on the `reg_twohop` shape. Each needs a failed commit in the left
  region to survive the change. In the model that takes a failed tail
  punch; in a file it is routine, since §R6.3 step 4 punches from the
  block after `prev_end`, so a failed commit that starts in `prev_end`'s
  block survives in part, and a small one whole;
- the tail re-read has one (`reg_probe_notail`);
- the view's own header compared in the probe has none: unshown;
- two passes are themselves defeated at four positions, which the
  model's three did not reach, by the hand trace in the journal entry's
  "Round 5": k passes by k frees.

On tombstones, the model's round 3 (its own PR) checks round 5's probe
with its in-progress fix, with atomic header reads, and supports it:

- one pass on tombstones passes the hand trace at four positions
  (`reg_tomb_f1`), the lag shape (`reg_tomb_lag`), cleaning
  (`reg_tomb_clean`), a crash (`reg_tomb_crash`) and an open during a
  change in progress (`reg_tomb_ip`); one length read is enough
  (`reg_tomb_nolen2`);
- `head_seq` is needed: without it the hand trace and the lag shape fail
  (`reg_tomb_f1_nohs`, `reg_tomb_lag_nohs`);
- the in-progress `Index` check is needed (`reg_tomb_ip_noidx` fails),
  and the header read again after it is needed (`reg_tomb_asis_iphdr`
  fails, "The in-progress change" above);
- the punch must follow the tombstone's sync
  (`reg_tomb_mut_punchfirst` fails `NoCorrupt`);
- the own-header comparison has no counterexample still. The draft keeps
  it: it costs no read, since the probe reads that position anyway, and
  round 6's argument for a `seq` issued again uses it.

The model's round 4 (its own PR) drops the atomic header reads (its
`MixedRead`: a read during a header write may return a mix of that
write) and checks round 6's and 7's rules, with its own fix for the
retry (`FixRetrySame`) on in every config. Its round 5 replaces that fix
with round 8's `Index` retry (`RetryIdx`) and the moved header retry
(`RetryMove`), which is this draft's rule since round 9 (§R6.3), and
re-runs the configs below on them. Its round 6 follows the draft's
position rule, re-runs `reg_r6_hsb` and `reg_r6_hold_open` on it, and
adds the second-move runs (`reg_r6_move2_r3`, `reg_r6_move2`); the
list's other figures with `PageDrop` are round 5's, except the last
bullet's, which are round 4's:

- step 3's byte comparison is needed, and the narrower rule fails
  ("A read that overlaps a write", above); with it, `reg_r6_mixed`
  passes (71,462 distinct states, depth 154);
- §R5 step 6 with mixed reads at either read, four positions and
  cleaning, passes (`reg_r6_mixed_step6`, 23,899,706 distinct states,
  depth 188);
- round 7's re-read, in its own steps, passes on the live writer's
  bounds (`reg_r7_iphdr_live`, 454,958 distinct states, depth 170); the
  header read first fails `ViewsSound` (`reg_r7_iphdr_first`);
- a reissued `seq` is reached and covered ("The same re-read covers two
  more cases", above). The second bullet's check (a), the view's own
  headers at their positions, does the work; check (b), a `seq` `v` or
  `h` with another nonce anywhere, is never decisive, and its case needs
  a third position the reissue configs do not have; it is kept on
  argument only;
- the bound decides refreshes in `reg_r6_hsb`: with the bound removed,
  a refresh there that presents would open again instead (the model's
  `BoundDecidesWitness`, a 37-state trace). With it, `reg_r6_hsb` passes
  every invariant (11,026,446 distinct states, depth 226), and so does
  the same shape with a kill and a writer open (`reg_r6_hsb_crash`,
  308,699,328 distinct states, depth 232). Its position check is needed:
  without it, `reg_r6_hsb_nopos` fails `ViewsCurrent` (a 44-state
  trace). So is "no header written twice with one `seq`": the retry from
  memory fails (`reg_r6_hsb_mem`, §R6.3). On the live writer's bounds no
  view carries a bound (`reg_r6_hsb_live`), so those say nothing about
  it;
- the headline configs pass on these rules: a crash (`reg_r6_crash`,
  69,281,149 distinct states), the hand trace (`reg_r6_f1`, 207,398,939),
  and four positions unshaped (`reg_r6_np4`, 5,669,464); the tombstone
  mutations still fail (`reg_r6_f1_nohs`, `reg_r6_mut_punchfirst`);
- the retry over the change's own header fails, both round 7's after a
  synced header (`reg_r6_retry_asis`) and round 8's after a failed
  header sync (`reg_r6_retry_r8`, `ViewsNoExcluded`, a 30-state trace);
  the moved retry, without dropped pages, passes every invariant,
  `ViewsSound` included (`reg_r6_retry`, 30,963,901 distinct states,
  depth 140). A second move: `reg_r6_move2_r3` passes the draft's
  claims to the end, and `reg_r6_move2` passed them to depth 85 before
  it was stopped;
- the writer open at another position, with a failed `MoveBlobs`,
  kills, a power loss and `PageDrop`, passes (`reg_r6_hold_open`,
  34,122,035 distinct states, depth 33). That config has no readers, so
  it checks the writer's side (the catalog never names a punched or
  reused region, and a writer open succeeds), and its reader invariants
  pass trivially; the same holds of the same bounds under round 8's rule
  (`reg_r6_hold_open_r8`). The open that syncs
  and reads its header back fails `PunchSafe` (`reg_r6_orb_drop`, §R6.4
  step 1);
- with dropped header pages, three runs of round 4 stopped at their caps
  with no violation (above); round 5 did not re-run them.

Also checked:

- the second move, as above;
- the cap on held positions: `reg_r6_cap` passes, and freeing a held
  position early fails `ViewsNoExcluded` (`reg_r6_retry_freeheld`,
  `reg_r6_cap_freeheld`);
- a reissue at a third position: reached; both runs
  (`reg_r6_reissue3_h5` and `_nogoneb`) were stopped at a 90-minute cap
  at depth 49 with no violation of the draft's claims, with or without
  gone check (b). Whether (b) is needed is still not shown either way,
  so (b) stays, as argued;
- the writer open taking a held cold region, as a mutation (the design
  journal's "For the model" item 17): it fails `WriterReopens`
  (`reg_r6_hold_unnamed`).

**Choice 5 (decided 2026-12-18): every refresh reads every header, on
ABA-proof headers (tombstones).** One pass: one 4 KiB read per region per
refresh, and one length read. That is 25 reads (100 KiB) at 4 hours of
retention at 8 MiB, 14 at 16 MiB; 121 for the 24-hour recording at
8 MiB, 60 at 16 MiB; and 1,629 (6.7 MB) for a 14-day linear recording at
8 MiB, 807 (3.3 MB) at 16 MiB: half of round 4's two passes. A reader on
the writer's host reads them from the page cache. The writer pays one
tombstone per freed region (§R7.3). A hint record that tells a refresh
where the writer went can come later, as a 6.x addition; it must keep
every condition above.

**`TailSure`, not adopted.** The model (its own PR) checked another way
to one pass, without tombstones: when a change completes, the writer
makes sure the left region's records after `prev_end` no longer check,
retrying a failed tail punch, else overwriting those frames, else
stopping with the error (`reg_alt_onepass_shape`,
`reg_alt_onepass_faults`, both pass at three positions). It answers
exclusion without the headers: a commit the change excludes reads as
gone, and step 5's re-read catches one that went during the probe. It
does not answer a view left behind. With three positions and four
header writes, the writer, already in a later region before the refresh
began, moves into a position the pass has read and frees the one it has
not, so a refresh reports nothing new after the writer has moved on: the
model's `reg_lag_tailsure` fails `ViewsSound` (round 3). Rounds 5 and 6
said this needed four positions, by hand; the model's round 2, which passed
with three, had only three header writes. The same shape on tombstones
passes (`reg_tomb_lag`). With tombstones, one pass is enough without `TailSure`
(above). With both, the probe is the same one pass and the same
re-read, and `TailSure` adds nothing to it. Each costs something
different: tombstones a layout change (`role` 2, `head_seq`), and one
4 KiB write, one allocated block and a batched full sync per freed
region; `TailSure` no layout change, but a write into a region the
writer left after a failure, which §R6.4 otherwise forbids, which
overwrites the frames in `prev_end`'s block in place, and which can
itself fail and stop the writer.

**Probing only every N refreshes is not sound,** with or without a probe
whenever step 2 found records:

- a refresh that found records and skips the probe presents them without
  knowing whether the writer has excluded them (ring finding B5: a commit
  whose sync failed stays readable in the page cache after the writer
  has left the region with `prev_end` before it and synced the new
  header);
- a refresh that found nothing and skips the probe reports no change
  while the writer may have left the region and committed in the next
  one, so its view is the log of an instant before the refresh began
  (the model's `reg_asis_refresh_lag`), and it does not re-read its tail
  (step 5), so a dropped failed commit stays in the view.

Both break the property the model checks as `ViewsSound`: a refreshed
view is the log as the file held it at some instant during the refresh.
A probe every N refreshes is sound only under a weaker property (the
log at some instant since the last probe), a new contract for every
reader of a live file. Under the owner's rule, soundness first, this
draft does not adopt it.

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

**A file overwritten in place.** The device and inode check does not see
a file whose bytes are replaced in place under a reader: an earlier copy
of the same file restored over the path the reader holds (§R10: a
restore places each object at its position), or another file copied
over it (`cp other.dendro held.dendro`). An earlier copy has the view's
`file_uuid`, and a region file has no `generation` (§R1), so §12.1's
same-file check passes it. A reader reports both as `Evicted`, within
the limits below.

- **Another file** holds another `file_uuid` in every region header, so
  step 1 finds the view's head region gone (§R2.2) and opens again. The
  open reads another `file_uuid` in the file's header, which §12.1's
  same-file check refuses.
- **An earlier copy.** Every open a refresh makes (steps 1 to 5, and
  §R8.3's when a reference names a region that was freed) is compared
  with the view it would replace. So are a reader's reopen and the
  first open of its synced view, which compare with the plain view. For
  a synced view, the open compared is the one before §R2.5 cuts it at a
  last commit that nothing numbered one more follows. A failed sync can
  drop the marker after a synced commit, and that cut then leaves out
  the synced commit too. Comparing the cut open would report a writer's
  dropped pages as a restore.

  Let `k` be 0 for a synced view whose last record is a commit with
  operations, 1 for a view whose last record is a marker, and 2
  otherwise. In a head region, every record after the last one whose
  sync returned is either the owed marker or the one failed record after
  which the writer leaves the region (§R2.5, §R6.4). That is two
  records, whose pages a failed sync can drop. A synced view's last
  commit with operations is synced. A synced view can end with the
  marker after that commit, or with an `Index` whose sync failed after
  that marker. The open is `Evicted` if:
  1. the newest head header it read (its change in progress, else its
     base) has a `seq` below `v`. The view's head header was synced
     before any record of its log was written (§R6.3), and a position's
     durable value only increases (§R2.7). So a later open finds that
     header or a head with a higher `seq`. A view whose open found a
     change in progress holds the base as its head, so its `v` is the
     base's `seq`, and the in-progress header, which may not be durable,
     is not compared. No view outlives a power loss.
  2. a header or tombstone in the vector it read holds `v` with another
     `nonce`. The view's head header is durable, and a later write to
     its block, a tombstone or another region's header, carries a higher
     `seq`. A writer open takes its next `seq` above every one it reads
     (§R8.3), so no writer issues `v` again. A write to that block that
     fails partway can leave no `seq` there; but the block is written
     only once a later head, with a higher `seq`, is durable (§R7.2), and
     a writer open reads that head or a newer one, since the newest head
     is never freed.
  3. it reads the view's head as its base, with the same `seq` and
     `nonce`, and its last record's number is more than `k` below the
     view's.
  4. a head header in the vector it read, with a `seq` above `v`, names
     `v` as its base, and its `first_number` less one is more than `k`
     below the view's last record's number. A writer leaves a head
     region with `prev_end` after the last commit with operations or
     `Index` whose sync returned, and `first_number` one more (§R6.3,
     §R6.4), so only the records `k` allows for lie beyond it.

  Without a restore none of these happens. The fourth sees a copy taken
  within the view's head region once a writer has opened it: the open
  after an unclean end changes region at once (§R6.4), and the new head
  names the view's head with the copy's shorter log. The second sees a
  copy taken before a region change once its writer has issued `v` for
  a head of its own.

  A region file never shrinks under a writer. A header block that step 1
  reads past the end of the file opens again, and the open is compared
  as above.

  What is not reported:
  - A copy that lacks no more than `k` records is read as a failed
    commit's dropped pages are. The refresh takes the copy. Only a plain
    view can lose a commit with operations that way (its last, with no
    marker after it), and that commit may be a failed one (§R8.3). A
    plain view ending in an `Index` can lose it and the marker before it.
    A synced view can stop showing its last commit when the marker after
    it is dropped, by a copy or by a writer's failed sync: §R2.5 then
    cuts the open before that commit. The file still holds the commit,
    and the synced view shows it again once a record numbered one more
    follows it, or a later head's `prev_end` is at or after its end.
  - A copy whose writer has gone on in the view's head region past the
    view's last record number, as after a copy of a cleanly closed file
    (§R6.4 step 3), and a copy whose regions that would show the restore
    (its own head at `v`, and the heads that name `v`) have all been
    freed or overwritten. The file then holds no trace of the restore,
    and a refresh takes the copy's history, which can lack commits the
    view presented, synced ones included.
- **A blob read under a held view** (`read_snapshot`, which does not
  refresh) uses §R8.3's rules. A region whose header the copy does not
  hold is `Evicted`. A range past the copy's end, or bytes that fail the
  CRC, are compared again against a fresh open (§12.3). The open no
  longer names the item, so the read is `Evicted`. A blob whose bytes
  the copy holds at the same range is returned. It is the same in both
  files, since a region's bytes under one `seq` and `nonce` only grow.

While the overwrite is unfinished, the file can be empty, hold only the
start of the copy, or be part one file and part the other. A refresh
can then return an error other than `Evicted`, such as `NotAnArchive`
for an empty file, or `Corrupt` for a record the view names whose
bytes the copy has replaced. The copy is whole once the file has its
bytes and its length; a refresh is then compared as above.

Each check compares the open's result with the view, and reads nothing
more. The handle keeps its view when the check fails. A later refresh
of the handle opens again and is compared again: it returns `Evicted`
while the file holds a trace of the restore, and takes the copy's
history once it does not. So a caller that gets `Evicted` from a
refresh opens the path again, and does not retry on the handle.

### R8.3 Reading a blob, and `Evicted`

A read of a blob reads the range, checks its CRC, then reads its region's
header:

- the header holds the view's `seq` and `nonce` and the CRC checks: the
  bytes are the item's;
- the header holds them and the CRC failed: read the blob's record again,
  and the 64 bytes after it. If the record is in a head region, past
  every `prev_end` that names that region, and neither it nor a record
  after it checks, it is a failed commit whose pages the kernel dropped
  (§7) and then evicted: `Evicted`. Only a plain view can hold such a
  record; a synced view never does (§R2.5). An acknowledged commit that
  nothing follows yet (its marker not yet written) and that is damaged
  in place reads the same way, as `Evicted` rather than `Corrupt`; that
  is the cost of telling dropped pages from damage without the writer.
  Otherwise the region is damaged (`Corrupt`) unless the header vector
  moved (§12.3's re-check);
- otherwise (another `seq`, or a header that does not check): `Evicted`,
  whatever the CRC said.

A refresh that meets a reference naming a `seq` its vector does not hold
(an `Index`, a part, or a `MoveBlobs` `to`) opens again, and the open
reads that region's header. A reader may instead extend its vector:
a view's header vector is extended as it reads: when a reference the view
holds names a `seq` the vector does not have (a cold region or head region
created after the view's open, met in a `MoveBlobs`, a later `Index` or
a part's `ref` that refresh read), the refresh that read the reference reads that
region's header and adds its `(seq, nonce)` to the vector; if the header
does not hold that `seq`, the region was already freed or reused, and the
refresh opens again (§R5). So every blob read compares `seq` and `nonce`.

A `seq` can be issued twice, and the nonce is what makes that safe, here
and in §R2.3. The next `seq`, for a header or a tombstone, is one more
than the largest of the highest of any header or tombstone in the header
vector, the `Regions` section's `high_seq` (after its list) in the
newest `Index`, and, at a writer open, the highest `seq` any `MoveBlobs`
in the base's log names (in its `to`). The last only skips numbers, so
it cannot make two regions share a `seq`; without it, a cold region
that a `MoveBlobs` names, freed since with its tombstone overwritten by
a header a power loss tore (§R2.7), leaves its `seq` in neither the
vector nor the newest `Index` when no `Index` was written after it was
opened, and the open would issue it again to a region of another role
or position, which every later open of that log refuses (§R7.8). With a
change in progress, the base is the older head region, whose log holds
every commit; the in-progress region holds only its `Index`. This rule
avoids most reuse, but not all: a retried header
whose write was torn reads as free, so the next writer issues its `seq`
again (§R12); and a header or tombstone whose write failed and whose
page was dropped and evicted leaves no trace of its `seq` if nothing
after it was written. (A header that a power loss left at a position
the file holds only in part is in no header vector, so its `seq` is not
counted; a writer open zeroes it before it issues a `seq` (§R6.4, "A
position held in part"), so it never reads again beside a reissue of
its `seq`, and no vector read after the power loss holds it.)
(Before round 5 a cold region opened after the
newest `Index` and punched at a writer open also left no trace; the
writer open now writes a tombstone there, with a higher `seq`.) In
each, the earlier header and this one differ in their nonces, so a
record or a vector entry of one never matches the other except with
probability 2^-64 for the vector and 2^-32 per frame for a record. A
view whose head or change in progress is such a header opens again once
it is gone (§R8.2 step 4's second and third bullets, "A `seq` issued
again" and "The in-progress change"). A head with a reissued `seq` can
carry a `head_seq` equal to such a view's `h`, which the first bullet,
"above `h`", does not open on; the second and third bullets do. The
model's round 4 (its own PR) reaches that case at the in-progress
position, fails without those bullets (`reg_r6_reissue_asis`) and passes
with them (`reg_r6_reissue`); a reissue at another position is argued
only. The `head_seq` fact
of §R8.2 is stated for synced head headers for this reason.

The header is read after the blob because the writer makes a region's new
use visible only after the header that announces it: it frees a region
(a tombstone, then a punch of the rest, §R7.3) only after the commits
that free it are durable, and syncs a new
header before any record of the new use. So a blob read that returned new
bytes is followed by a header read that shows the new `seq`. A call that
reads several blobs of one region reads the header once, after the last.

A capped (synced) open that fails on a record whose region's header
changed reports `Evicted`, not `Corrupt`.

A file overwritten in place under a held view (§R8.2, "A file
overwritten in place") reads by these rules. A region header holding
another `file_uuid` does not check. A blob that an earlier copy lacks
fails its CRC, or lies past the file's end, and §12.3's re-check finds
it gone. Both are `Evicted`.

## R9. Copies, verify and `open_bytes`

- **A plain copy** of a closed file is a valid file. A copy of a live file
  can mix regions from different moments; each record checks only under
  its own region's header, so items of a region caught mid-reuse read as
  `Evicted`. Use `snapshot_into`.
- **`snapshot_into`, `serialize`, `copy_sources_into*`, conversion from v4
  and v5** write a region file densely: head regions filled in order,
  segments in `last_ts` order as §10.6's copy orders them, documents last,
  one `Index` at each region start and one before `Closed`, each at most
  T, with parts (§R3.1) written to cold regions before the `Index` that
  first names them. Copies read regions oldest `seq` first and restart on
  `Evicted`, three runs in all. `snapshot_into` and `serialize` of a
  region file write a region file with its `region_bytes`, and of a linear
  file a linear file. The writer of `snapshot_into`, `serialize` and a
  conversion does not clean (§R7.4): a cleaning would move what the copy
  has written out of the order its head regions fill in, and the copy
  writes none of its source's dead bytes. `copy_sources_into*` commit
  through the caller's writer, which cleans after the commit as after any
  other. `copy_sources_into*` write the destination's layout,
  and a conversion in place the layout its writer is opened with. A copy
  of a region file is whole regions, at least one. Rows and caller rows
  come before the segments. `snapshot_into`, `serialize` and a conversion
  write the rows of one stream or one name in operations of at most 256
  KiB of rows, each row counted with 36 bytes of meta and the operation's
  name not counted, or of fewer rows when the room the commit has is less,
  or of one larger row, so that each fits a commit; `copy_sources_into*`
  stage the rows of one stream or one name as one operation of the
  caller's commit. dendro sizes each commit of a copy to the room the head
  region has when the commit starts, or, when its first operation does not
  fit there, to an empty region's beside the `Index` the region change
  will write: the `Index` of what is committed so far, as planned with its
  parts, and 64 bytes for the new regions' entries. A copy can fail where
  its source did not: rows, caller rows and clock offsets are copied
  before the segments, so a segment, a document or one row (a caller row
  with its name) that filled most of a region beside a small `Index` in
  the source does not fit beside one that entries which stay inline, such
  as clock offsets or a large metadata map, have grown. The copy is then
  refused and writes no file. Each caller-row operation of the copy adds
  an entry to the `Index`, so many small caller rows can also be refused
  when the `Index` leaves only a few KiB of a region. dendro reads the
  blobs a copy of a region file needs ahead of the writes, oldest `seq`
  first and in log order within a region, up to 256 MiB, and reads the
  rest as it writes them. A `copy_sources_into*` is one commit of the
  caller's transaction, so it must fit an empty head region beside the
  `Index`, or it is refused with nothing written (§R6.2). A copy inside a
  caller's `read_snapshot` does not restart: opening again would move the
  caller's view.
- **`verify`**: §12.5's checks on the newest head region's log; every
  blob a read can return, with §R8.3's header check; the `Regions` section
  against the header vector; every part that any `Index` in the newest
  head region's log names, since an open reads the first `Index`'s parts
  before it reaches a later one (§R5 step 4, §R7.2's `Index` hold) (each part's CRC, its encoding,
  its `entries` against its body, its `dead` length, no segment stated
  twice, §R3.1); that no `seq` is held by two headers or tombstones
  with one nonce; and, for every header and tombstone that checks, its
  position, its `file_uuid`, a `role` of at most 2, and its `head_seq`:
  equal to its own `seq` for a head header, and below it for a cold
  header or a tombstone. These header checks run at every depth; they
  cost one read per region. At `Depth::Full`, it also checks every head
  region's log to its `end`, every cold region's `Blobs` records and the
  `prev_seq` chain, and that each part an `Index` in the newest head
  region's log names is the one blob of a `Blobs` record with `count` 1
  in a cold region, a record that checks under that region's seed
  (§R2.3, §R2.6); an open checks a part only by its CRC and its region's
  header. Bytes after a region's end are not checked. They can be an
  earlier use's; in a left head region, a marker, a failed record or
  zeros after its `prev_end`; in a cold region, records written after
  the newest `Index`, or those of an attempt in which a write or sync
  failed (§R3); or, in a region a writer open gave its header block's
  end (§R3), anything that reads there. For a cold region that the
  newest `Index`'s `Regions` section does not list, the first record or blob that does not check is its end,
  and is not a problem by itself: a blob there that a commit after that
  `Index` names is checked as every blob a read can return is. A blob a
  `MoveBlobs` names in a cold region is not past the end of the log,
  whatever the cold region's `seq` against the base's. (Round 5 checked a tombstone's position and
  `file_uuid` only, and a header's `head_seq` only at `Depth::Full`,
  and the entry's tombstone table said "`head_seq` at most the record's
  own `seq`". This rule now replaces both.)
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
time whole, its ranges are its objects. The open cold region is shipped
the same way, in ranges, each before the first commit or `Index` that
names a blob or part in it, so that a restored file never names a range
that was not shipped. A cold region shipped in ranges while open is not
shipped again whole when it closes: its ranges are its objects, as a
head region's are, and only bytes not yet in a range are shipped, as one
more range. Objects are keyed by the region
header's `(seq, nonce)`, with the position in their metadata, not by file
offset. The `seq` alone is not enough, since a `seq` can be issued twice
(§R8.3): on macOS the per-commit sync is a barrier (§7), so a power loss
before the next full sync can lose a header whose sync returned, after
its region's ranges were shipped; the next writer issues that `seq`
again, and that use is shipped too. (Round 7's example, a retried
header torn over a synced one, no longer arises: §R6.3 writes no
header over one of its own change.) The
uploader deletes the objects of a region freed at a writer open, as it
does those of any freed region. The writer may not free a region until
the uploader has shipped the record that frees it and every record
before it (the punch floor, applied to freeing). That record is the
latest of these that apply: the commit that removed the region's last
live item; when an `Index` in the log of the base at that commit named
anything in the region, parts or inline references (§R7.2's `Index`
hold), the opening `Index` of the region change that ended the hold;
and, for a head region, the opening `Index` of the next head region,
without which a restore still needs the region's log. A head region
whose commits were all `Beat` or `PatchMetadata` never held a live
item, and the last applies alone. Without the third, a restore can lose
the newest head and the acknowledged commits in it: commit X retires the
last live row of head H1 and ships, the writer changes to H2, whose
`Index` is durable on the host but not shipped, H1's objects are
deleted, and the host is lost; the bucket holds neither H1 nor H2. If
an older head is left, a restore takes it, without commit X and the
commits before it in H1, or reports `Corrupt` when an `Index` in that
head's log, or the catalog the log ends with, names a region whose
objects have been deleted (§R5 steps 4 and 5). If none is left, the
open reports `Corrupt`, since the file has no head region (§R5 step 3).
Without the second, a restore can lose the region: the
base H1's `Index` names region R inline, commit X removes R's last item
and ships, R's objects are deleted, and the host is lost before the next
head's `Index` ships; the restored file's newest head is H1, whose
`Index` names R, which reads as zeros, and the open reports `Corrupt`
(§R5 step 4). The uploader deletes a region's objects once that record
has shipped. §R7.2 lists that floor among its conditions. A writer open
with an uploader attached frees nothing at open (§R6.4) until the
uploader has caught up with the log it found and, for a region that
§R7.2 keeps until the open's own region change has completed, has
shipped that change's opening `Index`. Tombstones are not shipped:
restoring the file is placing each object at its position, and a
position no object fills reads as zeros, which is free (§R2.2).

**Held positions and the uploader.** A header whose own sync failed is
never shown synced (§R2.5), so it is never shipped; a position held
after such a failure has no objects. A position left by an `ENOSPC` move
after a failed `Index`, or a writer open's in-progress position, had a
synced header, so its ranges may have been shipped. The uploader deletes
them when the held position is freed, and the record that frees it is
the completing change's `Index`. The existing floor applies: the writer
may not tombstone a held position until that `Index` has shipped. A
stale held header in a restore has a `seq` below the newest head's, so
it is harmless: §R5 takes the newest head and a reader sees the position
as free (§R6.4).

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
| growth: the header block landed, the extension to the whole region lost (a filesystem that does not keep the extension before the later write) | the file ends inside the last position, at most 4,096 bytes into it, its header block holding a header that checks or bytes that do not; the header's sync never returned | no header vector holds the position (§R5 step 2); the next writer open zeroes the block and syncs before it issues any `seq` (§R6.4, "A position held in part"), so the header never reads again |
| region change: header write torn | the new position's header does not check | the base is still the newest head; nothing acknowledged is lost; after a power loss, the next writer takes this position if it is the lowest free. (A live writer whose header write or sync failed, rather than tore, retries at another position and holds this one, §R6.3.) |
| region change: header synced, `Index` not | a header that checks, old or torn bytes after it | a change in progress (§R5 step 3); the base is read to `prev_end`; a live writer retries from the `Index`, without writing the header (§R6.3); the next writer open completes the change at another position and then frees this one (§R6.4 step 1) |
| a retried change's header torn, after the first attempt's header write or sync failed | the retry's position, another than the first (§R6.3), holds a header that does not check; the first position holds the first attempt's header if a later sync or flush made it durable, else what it held before | if the first header is on disk it is the newest head, a change in progress with no `Index`: the base is read to `prev_end`, and the next writer open completes the change at another position and frees the first (§R6.4 step 1). Otherwise the base is the newest head. Either way nothing acknowledged is lost, and the next writer may issue the torn header's `seq` again, with a new `nonce`, at whichever position it takes. The first attempt wrote no `Index`, since a failed header write or sync stops the change before step 3. An `Index` of an earlier use of the retry's position checks under a new header there only with probability 2^-32, and its `number` is at or below that header's `first_number`, so the open's search does not take it (§R5 step 3) |
| a header's own sync fails, a later sync of the file returns and writes its page; the retry at another position is in progress | the first header, durable; the retry's position as it was, or the retry's header whole or torn | an open finds the first header, a change in progress, or the retry's header if it checks, whichever has the higher `seq` that checks; either names the same `prev_*`, so the catalog is the base's to `prev_end`. No header was written over the first, so a read of either block mid-write is a read of a free region's block (§R2.8). Round 8 retried over the first header here, and an open could present a commit it excludes (the model, its own PR: `reg_r6_retry_r8`) |
| a region change after a commit, its marker written or not | the base's last commit, possibly its marker after it; the new header's `prev_end` at the commit's end | the commit is synced by §R2.5's second test; the base's log ends at the commit (§R2.4); a marker after it, whole, torn or lost, is outside the log; no rewrite is needed |
| freeing: tombstone written, its sync not returned | the region's first block holds the tombstone, the old header, or a torn mix that does not check; the rest not yet punched, since the punch waits for the tombstone's sync (§R7.3) | neither the durable catalog nor any `Index` in the base's log names the region (§R7.2, the `Index` hold), so its items are dropped in all three; a writer open frees it again if the old header is back (§R6.4) |
| freeing: tombstone synced, punch in progress | the tombstone; the rest partly punched | the region is free; its old records, where not punched, fail the seeded check under any later header |
| a change retried at another position (after a failed header write or sync, after `ENOSPC`, or at a writer open) completes; the writer is killed before a held position's tombstone | a header at each held position naming the base, its `seq` below the newest head's | the open takes the newest head; a held position is free to a reader, since no catalog item names it, and a writer open frees it (§R6.3, §R6.4) |
| cleaning: `Blobs` written and synced, `MoveBlobs` not durable | a cold region no catalog names | the cold region is free; the blobs' old copies are still live in the victim, which was not freed |
| cleaning: `MoveBlobs` durable, victim not yet freed | both copies present | the catalog names the new copies. The victim is kept while an `Index` in the base's log names it (§R7.2's `Index` hold), as the base's opening `Index` usually does (§R7.4 step 6); a writer open keeps it while an `Index` in the base's log it reads names it (§R6.4), and it is freed by §R7.2 after a region change whose new `Index` does not name it. Otherwise it is free and is freed (tombstone, punch) by the next writer's open when it rebuilds the free set |
| cleaning: the `MoveBlobs` sync fails, its bytes persist; the writer's change of region writes its header, the header's sync fails, the retried header at another position is torn by a power loss, and the first header did not reach the disk | the retry's position's header does not check, and the first position holds what it held before the change; the left region is the newest head again, the `MoveBlobs` in its log; the cold region still in place, since §R7.2 holds it until the change completes, and the retry took a position whose block was a tombstone or did not check, never the held cold region (§R6.4 step 1's rule) | the open adopts the `MoveBlobs`, as in the next row. If the first header did reach the disk, it is the newest head, a change in progress, and the base is read to `prev_end`, without the `MoveBlobs`; the cold region is then named by nothing durable, and freed once the change completes |
| cleaning: the `MoveBlobs` sync fails, its bytes persist; the writer is killed after its change header is written and before the `Index`; the writer open's header, completing the change at another position, is torn by a power loss, and the first header did not reach the disk | the new position's header does not check, and the first holds what it held before the change; the left region is the newest head again, the `MoveBlobs` in its log; the cold region still in place, since a writer open frees nothing until the change it completes has completed, and writes its new header only where the block is a tombstone or does not check (§R6.4 step 1) | the open adopts the `MoveBlobs`, as in the next row (the model, its own PR: `reg_asis_open_punch` fails without the wait, `reg_hold_open` passes, both with round 7's writer open at the same position; with the open at another position, `reg_r6_hold_open` passes its writer invariants, and has no readers. Taking the held cold region, as a mutation, is not yet modelled) |
| cleaning: the `MoveBlobs` sync fails, its bytes persist, the writer is killed before it leaves the region | the `MoveBlobs` as the base's last record; the cold region still in place, since §R7.2 held it | the open adopts the `MoveBlobs`; the catalog names the cold region, whose header holds that `seq` |
| a sync fails, then a power loss before the next header is synced | the left region, possibly missing bytes after its last synced commit | it is still the newest head; its log ends at the first record that does not check; every acknowledged commit precedes the failed one |
| a sync fails, the writer changes region | the new header, `prev_end` before the failed record | the left region is read to `prev_end`; the failed record and later bytes are outside the log |
| killed after a commit's write, before its sync returned, the sync having failed | the commit's pages possibly clean and not on disk | the next writer's open writes the checked bytes again and syncs before changing region (§R6.4 step 2); if the pages were evicted, they do not check and the log ends before the commit, which was never acknowledged |
| `ENOSPC` while extending or reusing | the change or the commit not written | §R7.6; the file is as after a failed commit |
| parts written and synced, the `Index` that names them not yet durable (a region change, a cleaning's or a close's `Index`) | parts in the open cold region that no durable `Index` names | the base's `Index` and its own parts are read as before; the next writer open frees a cold region that holds nothing named (§R6.4), or keeps one that also holds named blobs or parts, the unnamed parts dead bytes in it |
| region change: parts and header synced, the new `Index` not | a change in progress; the base's parts, and the new ones, which no `Index` that checks names | the base is read to `prev_end` with its own parts, which are still live (§R7.1). A live writer writes the same `Index` again (§R6.3). The next writer open completes the change at another position (§R6.4 step 1): it builds the `Index` from the base's catalog and moves entries into parts as §R3.1 says, writing new parts as needed. The parts the failed attempt wrote are named by no `Index` that checks; they are dead bytes, and their cold region is freed when §R7.2's conditions hold |
| region change: the `Index`, naming new parts, fails its sync, after the header's sync returned; the writer is killed before the retry | the header; the `Index` whole, torn or absent; the parts' cold region still in place, since §R7.2 holds it until a change completes | if the `Index`'s bytes persisted and check, the change completed and its `Index` names the parts, which the hold kept. Otherwise a change in progress: the base is read to `prev_end` with its own parts, and the next writer open completes the change at another position (§R6.4 step 1), with an `Index` built from the base's catalog; the failed attempt's parts are named by nothing that checks, and their region is freed when §R7.2's conditions hold. A live writer instead writes the same `Index` again, with the same parts (§R6.3). After `ENOSPC` the retry is at another position, and the first position's header names the base; if its `Index` persisted, it names the parts, so §R7.2 holds them until the retried change completes, wherever it is |
| an `Index` naming parts fails its write or sync, its bytes persist, the writer is killed before it leaves the region | the `Index` in the base's log; its parts' cold region still in place, since §R7.2 held it | the open reads the `Index` and its parts; a writer open writes the `Index` again (§R6.4 step 2) and keeps the parts' region |
| a part rewritten by cleaning or by §R3.1's rule, the new `Index` durable, the old part's region not yet punched | both copies | the open reads the parts the base's `Index` records name; the old part's region is freed (§R7.3) when §R7.2's conditions hold, the `Index` hold among them |
| a segment of a part dropped or moved after the newest `Index` | the part with the entry live, the `DropSegments` or `MoveBlobs` in the log | the open merges the part's entry, then applies the log; the next `Index` sets its `dead` bit (§R3.1) |
| a sync fails and drops the commit's pages; a plain view had taken the commit | the head region's header unchanged; the commit's bytes, once evicted, read as what was there before | the open's log ends before the commit; a blob read of it in the plain view returns `Evicted` (§R8.3), and a refresh opens again (§R8.2 step 5) |
