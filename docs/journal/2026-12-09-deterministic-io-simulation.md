---
status: open
opened: 2026-12-09
updated: 2026-12-28
---

# A deterministic simulation of the v6 log's file I/O

## Goal

Run the v6 writer and its readers against a simulated filesystem under a
scheduler that a seed controls, so that interleavings, kills, power losses
and I/O errors are chosen, checked against a model, and reproduced from the
seed. The fault hook (`src/archive/v6/fault.rs`) interrupts one call of one
writer; it cannot interleave a reader with the writer, choose what a power
loss keeps, or tear a write.

Code citations are `file:line` at this entry's branch at 5632347. Its
library code is main's at 13da9d3 (the branch merged main in 2e3d625 and
7080311), and it changes no production behaviour.

## What is simulated

**The seam.** `sys::Handle` (`src/archive/v6/sys.rs`) is `std::fs::File`
in a build with neither `test-support` nor `cfg(test)`: a release build,
or any build a dependent makes. With either, `Handle` is an enum of a real
`File` or a `SimFile`, and every leaf call in `sys.rs` (open, read, write,
write zeros, sync, set_len, punch, preallocate, `SEEK_DATA`/`SEEK_HOLE`,
lock, rename, remove, directory sync) dispatches on it. So the crate's own
unit tests (`cargo test`, with or without `test-support`) run through the
enum; commit 9c2dad6's message says only `test-support` does, which is
wrong. A path under `/dendro-sim/<id>/` names a simulated file. The writer,
the store, the registry and the convert cache take a `Handle`, so the
production build is the same code with `Handle = File`. The Gate 2 bench
(`docs/journal/2026-11-18-single-file-log-container/gate2`), which depends
on dendro with default features, built in release against this branch when
it was based on 4fb9615; its `v6.patch` needed three hunks applied by
hand, one of which fails on 4fb9615 too.
The fuzz crate's five targets other than `sim` build dendro without
`test-support` too (`fuzz/Cargo.toml`).

**fault.rs stays separate.** It is a value the writer holds and it decides by
the position of a call among the writer's counted calls; the simulation
decides at each scheduling point from the chooser, for every task. The
hook runs first in each `sys` call and the simulated call second, so the
existing fault tests run unchanged on either kind of handle, and
`marker_then_crash` (below) combines the two: the hook picks the call that
fails, the simulation picks the crash image.

**The filesystem** (`src/archive/v6/sim/fs.rs`). Inodes with a length and a
map of 4096-byte blocks, each data, allocated zeros or a hole. Each inode
has a current image (what reads see) and a synced image, and keeps the calls
since its last sync as pending operations. Directory operations (create,
rename, remove) are pending until the directory is synced, or, in the ext4
and xfs modes, until a journal commit (below). A full volume
(`set_free_blocks`) fails a write that needs a new block with `ENOSPC`; in
`FullVolume::Apfs` a growing or shrinking `set_len` fails too and a punch of
allocated blocks frees them, as measured on APFS. Any call can fail with
`EIO`; a write can be short; a write larger than two sectors can be split at
a sector so a reader sees part of it. Process kills mark a pid dead: its
descriptors fail with `EIO` and its locks are released, and the page cache
(the current image) is kept.

**A failed sync.** Writeback marks the pages it failed to write clean and
does not retry them, so a sync that fails with `EIO` drops the inode's
pending writes, and a later sync succeeds without writing them. The error
is reported once, to the call that failed; a sync on another description,
opened later, does not see it (Linux reports writeback errors through
`mapping->wb_err`, an errseq, once per description that sampled it before
the error). Reads still see the dropped bytes (the page cache keeps
them). Pending metadata stays pending. ext4 and xfs write a dirty 4 KiB
block back whole, so the inode keeps the blocks that hold dropped bytes
(`Inode::dropped` in `src/archive/v6/sim/fs.rs`), and a later call that
dirties such a block writes it again whole from the page cache, up to the
length: a write into the block, a shrinking `set_len` that cuts into it
(ext4's `ext4_block_truncate_page` and xfs's `xfs_truncate_page` zero the
rest of the block and dirty it), or a punch that cuts into it. A dropped byte in a
block nothing dirties again stays off the disk. Unit tests:
`sim::fs::tests::a_write_into_a_block_a_failed_sync_dropped_writes_it_again`
and `sim::fs::tests::an_ext4_truncate_that_commits_lands_the_block_it_cuts_into`.

**Crash semantics** (`SimFs::crash`, `crash_image`, `sector_masks`). A power
loss builds each inode from its synced image plus the pending operations its
mode keeps, chosen by the chooser. Data survives per 512-byte sector: a
device writes a sector whole, from the page cache's content at some moment,
so each sector keeps a prefix, in call order, of the pending writes that
touch it. A write can land in some of its sectors and not others (a tear),
but a later write never lands in a sector where an earlier one was lost.
The draw is per write first (lost, whole, or each sector on its own), then
each sector is cut at its first write that did not land there.

| Mode | Metadata (length, punch, rename, create, remove) | Data writes |
| --- | --- | --- |
| `Ext4Ordered` | a prefix in call order; a sync of a file with pending metadata (a growing or allocating write, a length change, a punch, a preallocation) commits the journal, so earlier directory operations are durable; a sync of a file whose pending writes overwrite allocated blocks commits nothing else | a write that allocated or extended lands whenever a later metadata operation does, and so does every earlier write in a sector it shares; so does a shrinking truncate's rewrite of the block it cuts into, whenever the truncate lands (`ext4_block_zero_page_range` adds the block to the transaction's ordered data with `ext4_jbd2_inode_add_write`); others per sector; data past a length that did not commit is not kept |
| `Xfs` | a prefix; a sync of a file with pending metadata forces the log, as for ext4 | per sector; an extension survives only if all of its write landed; an allocated block whose write did not land reads as zeros |
| `Adversarial` | each on its own; directory operations only after a directory sync | per sector; the length a write extended survives on its own if part of the write landed |

The journal commit on a file sync follows `fdatasync`: ext4 waits on the
inode's `i_datasync_tid` and xfs forces the log only when the inode has
dirty fsync fields, so a sync after writes that overwrite allocated blocks
(most commit syncs since the zeros after the log, #118) commits no
directory operation. The calls that commit the journal are a growing
write, an allocating write, `SetLen`, `Punch` and `Prealloc`; the
allocating write is included because `fdatasync` must commit the block
allocation.

`in_order` (`SimFs::set_in_order`) restricts every mode to a prefix of each
file's pending calls, with the write after the prefix optionally torn.
The bounded tests, the fuzz target and most of the long run use it, so
that finding 1, which needs an out-of-order image, does not fail them; it
fails 2 of 3000 out-of-order seeds in each mode in the long run.

**The scheduler** (`src/archive/v6/sim/sched.rs`). Tasks are threads that
run one at a time; each simulated call is a scheduling point at which the
chooser decides whether another task runs, whether the power fails, whether
the writer's process is killed (mutating calls only, optionally after a
short write), and whether the call fails. Choices come from a `Chooser`:
`Seeded` (splitmix64 from the seed), `Bytes` (fuzz input) or `Replay` (the
exhaustive search). Data contents and the writer's random numbers come from
a separate generator seeded from the run, so the choice stream is the same
whatever the data. A step budget turns a hang into a failure.

**The workload and the oracle** (`src/archive/v6/sim/harness.rs`). One
writer task drives `ArchiveMut` through the public API: create, add a
source, tick, segment, evict, rebase, `sync_if_due`, close and reopen, and
full-volume episodes. Two reader tasks open the path with `Archive::open`
and read everything (sources, live rows, every segment's bytes) through a
plain or a synced view, or hold the view. The oracle is a tree of model
states: each commit the writer attempts adds a child of the state it was
built on, acknowledged or not. After every step, crash and reopen it checks:

1. a read returns exactly a state of the tree, or `Evicted`, or `Corrupt`
   (or an I/O error when a fault reached that reader);
2. after a power loss or a kill, the recovered state descends from every
   acknowledged commit;
3. it also descends from every state a synced view returned;
4. after a close with no fault, the file's length is the log's end;
5. `verify` passes on every image a writer left and on every crash image
   after reopen;
6. no task panics and the run ends within its step budget.

`Config::strict` (on by default) also fails a run on any `Corrupt`, since
the simulation damages no byte. `strict_stale` fails a plain read that
misses a commit acknowledged before the read began; it is off by default
(finding 2) and such reads are counted either way.

Two workload profiles: `Config::random` (the mix above) and `Config::punch`
(mostly segments and evictions, ten times the write-failure rate), which
reaches indexes, punches and failed extensions while readers open.

**Directed cases** (`src/archive/v6/sim/directed.rs`). `SimFs::before_call`
runs an action before a chosen call of a reader or a writer, outside the
filesystem's locks, so a test can put one handle's step at one point of
another's: a writer step in the middle of a reader's open, or a reader's
open (on another thread) between a writer's failed sync and its truncate.
`SimFs::before_failed_sync` does the same before a sync and then fails
that sync as a writeback error, dropping the pending writes (finding 7's
reproduction).

## What is not covered

- Multiple writer processes racing for the lock: one writer task only.
- Rebase into a different directory, symlinked paths, and the
  `rebased_dir_path` resolution.
- Network filesystems, Windows, and wasm `open_bytes` (no file I/O).
- Reads that see a torn page within a sector, and reordering of a single
  write's sectors without a crash (a reader sees a split write in two
  sector-aligned pieces only).
- A journal commit of one inode's metadata by another inode's sync: only
  the directory's operations are committed by a file's sync.
- What a failed writeback left on the device: the dropped writes are
  modelled as not written at all.
- ext4 delayed allocation. `Ext4Ordered` makes an allocating or extending
  write land whenever a later metadata operation survives. With delalloc
  a later metadata change can commit before the earlier write has an
  allocation, and a growing `set_len` journals `i_disksize` directly, so
  the real filesystem reaches crash images this mode excludes.
  `Adversarial` includes them. The ext4 counts below are a lower bound.
- A failed sync keeps a growing write's size change pending and drops its
  data. On ext4 with delalloc, `i_disksize` is set when writeback maps the
  blocks, so after a failed writeback the real file can be longer, the
  extension reading as zeros. The model is stronger than ext4 here.
- xfs moves the on-disk size at each completed ioend, so an extending
  write can survive in part with the size covering the part that landed.
  `Xfs` keeps an extension only if all of its write landed. The model is
  weaker than xfs here.
- The tear unit is a 512-byte sector. Finding 1 needs a write to land in
  some 512-byte sectors of a 4 KiB block and not others; it is real only
  on devices whose power-fail write atomicity is 512 bytes, not on 4Kn
  devices or devices that report an atomic write unit (NVMe AWUPF) of
  4 KiB or more.
- Writeback rewrites a dropped 4 KiB block only. xfs before 6.6, with
  large folios or with 64 KiB pages, dirties and writes a whole folio, so
  a later write into a neighbouring block of the same folio writes the
  dropped bytes again; finding 7's case within one writer may not occur
  there. I have not checked this on a kernel.
- `Ext4Ordered` forces earlier writes that share a sector with a forced
  write, not those that share only its 4 KiB block. Real ext4 writes the
  whole dirty buffer before the commit, so the ext4 counts keep some
  images ext4 cannot produce.
- The v4/v5 conversion path and the registry's sidecars.
- Time. The writer's wall clock (`now_ns`) advances 1 ms per call inside a
  run, but `DURABLE_INTERVAL` (10 s) and the rebase deadline (5 s) use
  `Instant`. A run takes under a second, so `sync_if_due` never finds a
  sync due and a rebase never meets its deadline; the paths that depend on
  either are not exercised, and a run that took longer than 5 s of real
  time would not be deterministic.
- Memory pressure and `mmap`.

## Findings

Each finding fails on main's code at 13da9d3; none is fixed here. Seeds
are for `run-seeds.sh` (or the test binary's `seeds_from_env`) with the
variables named; "random" is the default profile and "punch" is
`SIM_PUNCH=1`; "in-order" is `SIM_IN_ORDER=1`. Every seed cited in this
section, in the long-run table and in the mutation table was rerun at
commit 5632347, whose library and simulation code are this entry's final
ones, and failed with the class given; the mutation's seeds with the
mutation applied.

A seed cited here holds only for a commit whose library and simulation
code match 5632347's. Every simulated call is a scheduling point that
draws from the seed's choice stream, so a change to the library that adds
or removes a file call shifts every later choice. The merge of main in
2e3d625 did this: #119's `ReadAt::read_vec_at` (`src/archive/v6/io.rs:24`)
reads the length before a read over 1 MiB, one more call per segment read.
At 4879b24 with that length read removed, twelve (configuration, seed)
pairs recorded at ce5c42d fail again with their classes, and with it all
twelve pass: random in-order 4291 in all three modes, 488 and 1334 in
adversarial and ext4, 39 in adversarial and xfs; punch in-order
adversarial 63; out-of-order adversarial 541 and ext4 426. Seeds recorded
before 2e3d625 do not reproduce at 5632347 and are not cited.

1. **A sync marker lost before a whole commit is reported as damage.**
   Commit A is synced and acknowledged; its sync marker (64 bytes) is
   written without a sync of its own (§2.4); commit B is written after it;
   the power fails before B's sync. A device that writes each 512-byte
   sector whole from the page cache keeps, in each sector, a prefix of the
   writes to it, so it can lose a part of the marker only where that part
   shares no sector with B. Two cases: the marker crosses a sector
   boundary (it starts at a sector offset above 448), and its first
   sector is lost while its second, which B starts in, and B land; or the
   marker ends at a boundary (sector offset 448), shares no sector with
   B, and is lost whole while B lands. When the marker lies in one sector
   that B starts in, B cannot land there without the marker, and the open
   finds the end of the log at the marker. In both cases the open fails
   with `Corrupt` ("the record at offset N, which the log or the newest
   index's LiveRecords names, does not check"): the restart is raised at
   `src/archive/v6/log.rs:1105` with the marker's offset as damaged,
   because a record numbered past the end of the log checks, and
   `open_counting` returns `damaged_record` (`src/archive/v6/log.rs:406`)
   at `src/archive/v6/log.rs:387` once the restarts run out. This holds
   for every reader and every writer, so A is lost with the file. §2.4
   assumes a valid record followed by another valid record is whole on
   disk. The finding needs a 4 KiB block whose 512-byte sectors land
   separately at a power loss: it is real on devices whose power-fail
   write atomicity is 512 bytes, and not on 4Kn devices or devices that
   report an atomic write unit (NVMe AWUPF) of 4 KiB or more.
   Reproduction:
   `a_lost_marker_before_a_whole_commit_leaves_the_acknowledged_commit`
   (`#[ignore]`, fails): the marker at 992 crosses the boundary at 1024,
   its first sector is lost, its second sector and B land. The controls in
   `a_kept_marker_opens_after_a_power_loss` pass, among them the marker
   lost whole with B landing in every sector it does not share with the
   marker. Out-of-order seeds (no `SIM_IN_ORDER`): adversarial 563 (the
   marker at sector offset 480) and 2840 (offset 448); ext4 and xfs 563
   and 2269 (offset 448). Counts in the long run: 2 of 3000 in each mode.
   Status, 2026-12-10: fixed by FORMAT-v6.md §2.4's lost-marker rule. At
   80a145d, the fix's base, seeds 563 and 2840 no longer reproduce (the
   library's calls changed since 5632347); of out-of-order seeds 0..3000,
   this finding's message is given by adversarial 823, ext4 2269 and xfs
   823 and 2269 (the record at offset 496, sector offset 496, for 823; at
   7785920, sector offset 448, for 2269). With the fix all four pass, and
   so do 563 and 2840, but the fix adds file calls, which changes each
   seed's schedule. In ext4 and xfs 2269 the open applies the rule (at
   7785920); in 823 it never does, so 823's pass is not evidence for the
   fix. With the open's rule removed, ext4 and xfs 2269 fail again with
   this finding. Of out-of-order seeds 0..3000 with the fix, no seed fails
   with this finding's message ("the file a dead writer left does not
   open"); 15, 13 and 14 seeds (adversarial, ext4, xfs) fail with the other
   findings' messages (findings 3 and 4 and invariant 1's missing file),
   against 17, 19 and 20 at 80a145d. These counts are at 8e17c95.
   Status, 2026-12-11: after rebasing onto 367fd72, the same sweep gives
   15, 13 and 14 failing seeds before the writer writes a commit's owed
   marker ahead of any other record (FORMAT-v6.md §2.4, "Synced
   records"), and 12, 8 and 9 with it, all with findings 3's and 4's
   messages or invariant 1's missing file. Invariant 5 now accepts a
   `LostSyncMarker` only at an offset where the simulated filesystem saw
   a marker's write; with the accepted offset moved by 8, ext4 and xfs
   2269 fail invariant 5 at 7785920.
2. **A plain refresh can stop at a punched record after its view.**
   `append_forward` (`src/archive/store/mod.rs:911`) frames records after
   the view's end; when a punch removed a record there and some records were
   already framed, it returns the partial view, which misses commits
   acknowledged before the read began, until the next refresh. Traced on
   a seed recorded before a7a1b32; not re-traced at 5632347. Not a
   wrong answer under invariant 1 (the view is an older state), so it is
   reported, not failed, by default. With `SIM_STRICT_STALE=1 SIM_LAX=1`,
   random in-order adversarial seeds 0..1008 fail 53 times on a stale
   plain read, among them seeds 0 and 2 (and fail twice on finding 5, 482
   and 770). Seed 20's stale read is a reader whose read began on the file
   one rebase renamed over the path and ran across the next rebase's
   rename; I have not traced it to a line, and I do not know how many of
   the 53 are this finding and how many are a reader's view across a
   rebase.
3. **An open whose search predates an appended index reports `Corrupt`.**
   The backward search reads its chunk; the writer then appends a marker and
   an `Index`; step 5's forward chain reads past the candidate onto both,
   and `build` rejects an index after the newest index as `Corrupt`
   ("record N after the newest index is a second index",
   `src/archive/v6/log.rs:1216`). No crash is needed. Random in-order seeds
   1050 and 1688, in all three modes; punch in-order 374 and 821.
4. **A synced read reopens over a capped file whose index was punched.**
   `open_view` with `synced` (`src/archive/store/mod.rs:391`) reopens over
   `Capped`, whose length is fixed. When the first open legitimately
   returned an older log (§4.2 step 6, `being_written`) and the writer
   punched that log's index meanwhile, the capped open cannot see a length
   change, falls back to an older index whose records were punched, and
   reports `Corrupt` with `damaged_record`'s message. Random in-order seeds
   129 and 225 in all three modes; the largest class in every
   configuration of the long run.
   Fixed 2026-12-28 (see "The five linear seeds that failed at c47bd32"):
   when the cut open reports `Corrupt`, `open_view` opens again, up to
   three times. In the three seeds traced
   there, the first open returned the whole log, whose last commit was
   not yet followed by its marker, not an older log.
5. **A create whose directory sync failed is never made durable.**
   `create_in` (`src/archive/v6/writer.rs:463`) returns the error after the
   rename; a retry gets `AlreadyExists`; `ArchiveMut::open` syncs the
   directory only for a rebased file (the `if` at
   `src/archive/v6/writer.rs:1106`), so acknowledged commits are lost with
   the file at the next power loss in `Adversarial` mode. In the ext4 and
   xfs modes the first commit's sync commits the journal, because that
   commit grows the file with the zeros after the log, so the rename is
   durable from then on; the long run found no such failure in either.
   Random in-order adversarial seeds 482 (the file a dead writer left is
   gone) and 770 (an open finds no file); punch in-order adversarial 486
   and 530.
   Fixed 2026-12-28 (see "The five linear seeds that failed at c47bd32"):
   a writer's open syncs the directory of every file. Seed 770's create
   was killed at the directory sync, not failed by it.
6. **Open's damage rule fires on two different punched-index fallbacks.**
   `open_counting` (`src/archive/v6/log.rs:363`) reports damage when two
   consecutive attempts restart on the same record with different lengths.
   In a punch-profile seed traced before a7a1b32, attempt 1 restarts on
   record 560 (punched under it); attempt 2's newest index (7135096) is
   punched under it too, so it falls back to the first index and stops at
   560 again; the next attempt would have found the new index. Punch
   in-order seeds 93 and 159 fail with the same message from an open in
   all three modes (not re-traced at this commit), and so do random
   in-order seeds 1410 and 2705 (not traced).
7. **A record or marker written before a failed sync stays in the log
   unwritten.** A failed `fsync` marks the pages it could not write clean
   and reports the error once (see "A failed sync" above). The writer
   keeps in the log bytes it wrote before such a sync, and nothing writes
   them again; at the next power loss they are what the disk held before
   (zeros), and commits acknowledged after them are lost or the file does
   not open. The long run found two ways.

   Across a writer's death (the "fsyncgate" behaviour). Writer A's commit
   C is written and its sync fails; A is killed before it truncates C
   away. Writer B's open finds C as the last record and syncs it (§2.4:
   `truncate_tail`, called at `src/archive/v6/writer.rs:1076`, or the
   sync at `src/archive/v6/writer.rs:1097`). C's pages are clean, so B's
   sync writes nothing and succeeds; the error went to A's description,
   so B's never sees it. B's commits after C are acknowledged, and C's
   bytes are lost at the next power loss. Punch in-order seed 1381 in all
   three modes: a 2,273,312-byte segment record at 652312, the writer
   killed at its truncate, the next writer's open truncating to the
   segment's end.
   Reproduction:
   `sim::directed::a_record_whose_sync_failed_survives_the_next_writers_open_and_commit`
   (`#[ignore]`, fails: "a blob at offset 984 does not match its CRC");
   its control with C's sync succeeding,
   `a_synced_record_survives_the_next_writers_open_and_commit`, passes. A
   possible fix: the open writes the unsynced last record's bytes again
   before its sync, so its pages are dirty and the sync writes them or
   fails.

   Within one writer. Commit A's marker is written after A's sync; the
   next commit's sync fails and drops the marker; the writer truncates to
   the end of its log (`truncate_tail`, from `append_moving`'s error path
   at `src/archive/v6/writer.rs:1317`), which keeps the marker, syncs,
   and appends after it. ext4 and xfs write the marker's bytes again only
   if a later call dirties their 4 KiB block: the truncate's rewrite of
   the block it cuts into, or the next commit's write. Neither reaches a
   part of the marker in an earlier block. Random in-order seed 7546 in
   all three modes: the marker at [10010608, 10010672) crosses the block
   boundary at 10010624, and its first 16 bytes stay unwritten. Punch
   in-order seeds 755 and 613 in all three modes, and 693 in ext4 and
   xfs, cross a block boundary too; in 346 the marker ends at a block
   boundary, so the truncate rewrites nothing; in 1243 the file ended at
   the marker, so the truncate did not shrink it. A possible fix: after a
   failed sync, the writer writes the bytes it keeps in the log since its
   last successful sync again before its truncate's sync.

   Every seed above was traced in adversarial mode (each failed sync,
   what it dropped, and the calls on that file until its next successful
   sync), and 693 and 1381 in ext4 too. Counts: 1 of 10,000 random
   in-order seeds per mode; 5 of 5000 punch in-order seeds in adversarial
   mode and 6 in ext4 and xfs (ten times the write-failure rate).
   Before 5632347 the simulated filesystem dropped writes by byte range
   and rewrote only the block a truncate cut into. At ce5c42d that model
   failed 2 random and 54 punch seeds on finding 7. Two of them (random
   4291 and 488) were traced to a later write into the marker's block that
   a real filesystem would have written back; the rest were not traced.

   Fixed after this entry, in [Writing the bytes a failed sync dropped
   again before the next sync](2026-12-10-rewrite-after-a-failed-sync.md):
   the directed test above is no longer ignored, and
   `sim::directed::a_marker_across_a_block_boundary_survives_a_failed_sync_after_it`
   and `a_marker_ending_at_a_block_boundary_survives_a_failed_sync_after_it`
   reproduce the case within one writer. That entry also records two
   faults in main's code that the sweeps after the fix reached.

Findings 3, 4 and 6 return `Corrupt` to a reader while a writer works,
which invariant 1 allows; the oracle never saw a wrong row or byte.
Findings 1, 5 and 7 lose acknowledged commits.

## The long run

At 5632347 (main's library code at 13da9d3), `strict` on, one 16-core machine shared with other jobs (load
average about 46 while it ran), each configuration split into 14 shards
run in parallel, the nine configurations one after another: 54,000 seeds
in 13 minutes 30 seconds. The random profile with in-order images, seeds
0..10000 per mode; the punch profile with in-order images, 0..5000 per
mode; the random profile with out-of-order images, 0..3000 per mode.
Failures by the first violation, one run each (rerun a seed with
`run-seeds.sh <mode> <seed> 1` and the same variables):

| Run | Failed | Classes (example seeds) |
| --- | --- | --- |
| random, adversarial | 56 of 10000 | finding 4, 29 (129, 225); finding 5, 12 (482, 770); finding 3, 11 (1050, 1688); finding 6's message from an open, 2 (1410, 2705); finding 7, 1 (7546); a synced read "the newest index, or a record between it and the last record, does not check", 1 (8254, not traced) |
| random, ext4 | 48 of 10000 | finding 4, 33; finding 3, 11; 1410, 2705; 7546; 8254 (the adversarial seeds of these classes, and four of finding 5's seeds fail as finding 4 here) |
| random, xfs | 48 of 10000 | the same seeds and first violations as ext4 |
| punch, adversarial | 180 of 5000 | finding 4, 77 (39, 103); finding 5, 51 (486, 530); finding 6's message from an open, 35 (93, 159); finding 3, 8 (374, 821); finding 7, 5 (346, 755, 1243, 1381; `verify` 613); plain read `Corrupt` with finding 6's message, 4 (227, 2963, not traced) |
| punch, ext4 | 130 of 5000 | the adversarial classes without finding 5; finding 4, 78; finding 6's message from an open, 34; finding 7, 6 (693 added) |
| punch, xfs | 130 of 5000 | the same seeds and first violations as ext4 |
| out of order, adversarial | 20 of 3000 | finding 4, 8 (129, 225); finding 3, 4 (304, 1050); finding 5, 4 (482, 770); finding 1, 2 (563, 2840); finding 6's message, 2 (1410, 2705) |
| out of order, ext4 | 19 of 3000 | finding 4, 10; finding 3, 5; finding 1, 2 (563, 2269); 1410, 2705 |
| out of order, xfs | 18 of 3000 | as ext4 without 1688 (finding 3) |

No run reported a read returning rows or bytes no commit made, a hang, or
a panic. Finding 7's counts fell from 2 random and 54 punch seeds at
ce5c42d, because since 5632347 a later write into a dropped block writes
it again (see finding 7). Two classes are not traced: the synced read of
8254, and the punch profile's plain-read `Corrupt`.

## The five linear seeds that failed at c47bd32

Added 2026-12-28. On main at c47bd32 (and at 9d54918), the random profile
in adversarial mode with in-order images, seeds 0..1000, linear layout,
failed five seeds: 103, 249, 631, 770 and 914. Reproduce one with
`SIM_IN_ORDER=1 run-seeds.sh adversarial <seed> 1`. Each was traced with
`SIM_TRACE=1` on a binary built from c47bd32, with a print added (not
committed) in `open_view` (`src/archive/store/mod.rs`) to show which of
its opens failed, and with the trace line for read errors that the
harness now prints (`classify_error`). Two causes; both were defects, one
in the writer's open and one in the reader's synced open.

| Seed | First violation | Fault sequence | Cause |
| --- | --- | --- | --- |
| 249 | invariant 1: an open failed with no fault reaching it, "No such file or directory" (20 times) | the create's two writes, sync and rename land; `EIO` at its directory sync; the create is retried and gets `AlreadyExists`; a writer opens the file, which syncs no directory because the file is not rebased; state 1 is acknowledged; a power loss (at a later writer's open) keeps none of the unsynced directory operations, so the name is gone | finding 5 |
| 770 | the same (19 times), then "the file a dead writer left does not open" | as 249, with a kill at the create's directory sync instead of `EIO`; the respawned writer gets `AlreadyExists`, opens, and 29 states are acknowledged (a rebase among them did not reach its rename, so it synced no directory); a power loss at a write removes the name | finding 5 |
| 103 | strict: a synced read returned `Corrupt`, "the record at offset 8136, which the log or the newest index's LiveRecords names, does not check" | a reader's synced read opens the file after a segment commit's sync and before its marker: the log ends at the commit (6895192, the file's length), no non-zero `sync` follows it, so the read opens again cut at 3867392; during that cut open the writer acknowledges states 28 to 30, is reopened, writes an index past the cut, and punches [8192, 589824), which holds the record at 8136 that the cut view's newest index names | finding 4 |
| 631 | strict: a synced read returned `Corrupt`, "the record at offset 521016 ... does not check" | a writer is killed writing the marker after state 12's tick commit; the next writer's open truncates to the commit (2582296), writes it again and syncs it; the reader's synced read then finds the log ending at that commit with the file's length there, so nothing follows it, and opens again cut at 2580872; during that cut open the writer acknowledges states 13 to 31, punching [524288, 2576384) at state 19, which holds the segment record at 521016 that the cut view's index names, and rebases the file at state 24; the reader stays on the old file | finding 4 |
| 914 | strict: a synced read returned `Corrupt`, "the newest index, or a record between it and the last record (at 11068024), does not check" | the synced read's first open ends at a commit at 11069424 with no marker after it; cut at 11068088; during the cut open the writer acknowledges states 29 to 32 and punches [8192, 2973696) and [2973696, 6070272), which hold the indexes and records the cut open falls back to; it falls back to the first index (168) and reads zeros from 8192 | finding 4 |

**Finding 5 (249, 770).** `create_in` returns the error of its
directory sync after the rename; nothing retried that sync, and
`adopt_locked_as` (`src/archive/v6/writer.rs`) synced the directory only
for a file whose header has `rebased_from`. FORMAT-v6.md §9 promises that
a name holds a valid archive or nothing, and §7 that an acknowledged
commit survives a power loss; a writer acknowledged commits in a file
whose name was not durable, so this is a defect, not a case outside the
format. Fixed in 721e28a: the open syncs the directory of the resolved
path for every linear file, and fails if that fails. The region writer's
open (`adopt_regions`) also syncs the directory at every open, but of the
path as given, without resolving symlinks; that is not changed here. The format document's §8.1
and §9 now say so. Directed tests
`sim::directed::a_writers_open_makes_a_create_whose_directory_sync_failed_durable`
and `..._killed_at_its_directory_sync_durable` failed before the change
with "No such file or directory" and pass after it. Retrying the
directory sync at the create's next successful file sync was not chosen:
after a kill there is no next sync in that process, and the next
writer's open is the first point every path reaches.

**Finding 4 (103, 631, 914).** `open_view` with `synced` opens the file
again through `Capped` when the last record is a commit that `held_back`
leaves out. `Capped::len_now` returns at most the cut, so the cut open
never sees the length change that §10.1 guarantees before a punch, and
§4.2's restart rule reads the punched record as damage. §12.3 reserves
`Corrupt` for damage ("damage is never reported as retryable"), and
nothing in the file was damaged, so this is a reader defect; it loses no
commit, which is why the journal's first pass counted it under invariant
1's allowance. Fixed in b0da473, and changed after review: when the
cut open returns `Corrupt`, `open_view` starts again from the first open,
up to three times (`CUT_REOPENS`), whatever the length did. If the last
attempt's cut open fails too, it returns `Evicted` when the file's length
read after that cut open differs from the length that attempt's first
open read or from the length read after the previous attempt, and the
`Corrupt` otherwise. b0da473 reopened only when the length had moved
since the first open, and returned `Corrupt` after the third attempt.
That returned `Corrupt` for an undamaged file at the limit, when the
writer punched during every cut open, and when a second writer's growth
returned the length to the value the first open read (the same offset
drawn, 1 in 511, §10.1). The review of that commit counted a length
returning after a punch in 141 of 1000 seeds; no synced read in that
sweep returned `Corrupt` from one. I did not repeat that count. A record damaged in a file whose
length does not move ends in `Corrupt`. When both views name it, as in
`a_record_damaged_during_the_cut_open_is_corrupt`, the reopen's first
open reads it and fails (seen with a print in `open_view`, not
committed). In a file that does not change, the cut view names no record
that the first open does not also check: both read the same newest index,
and the cut removes only the last commit. The one record the cut open
checks further is its last one, whose blobs it reads (§2.4), and a blob
that fails there ends the log rather than giving `Corrupt`. So a record
that stays damaged is reported by the first open, not by this loop. In
probes with a record that the newest index names: filled with `0xa5`, in
a file grown by a block at every 1st, 3rd or 7th length read, the first
open returned `Corrupt` each time; with a 512-byte block zeroed, so that
it reads as punched, in a file grown at every length read, the first
open returned `Evicted`, which is §4.2's rule ("Restarts"), and
`Corrupt` when the file grew at every third length read or not at all.
`Evicted` at this loop's limit needs each of the four cut opens to fail
on a record the next first open does not find damaged: one punched under
the cut open, which the newer index no longer names, or one damaged and
then restored. An earlier version of this section and of FORMAT-v6.md
§12.1 said this loop reports a damaged record in a growing file as
`Evicted`; that was wrong.
Directed tests in `src/archive/store/cut_open_tests.rs`
cover the loop: each cut open fails while the length moves (`Evicted`),
each fails at an unchanged length (`Corrupt`), a record damaged during
the cut open (`Corrupt`), and a length that moves only between the last
two attempts (`Evicted`; red when the comparison with the previous
attempt's length is removed). Each was seen red: `moved` set to false turns
the first red, `moved` set to true the second, a failed cut open
returning `Evicted` at once all three, and b0da473's length gate the
first two. Directed test
`sim::directed::a_synced_read_cut_at_an_unsynced_commit_survives_a_punch_during_its_open`
pauses the cut open at its first read (two barriers in `before_call`
hooks) while the writer commits, evicts three back-to-back segments and
reclaims; before the change it failed with "the record at offset 544,
which the log or the newest index's LiveRecords names, does not check".
With row commits between the segments the punch kept every block that
holds a record's head or tail, and the cut open, which reads frames but
not blobs, passed before the change; the test writes the segments back
to back for that reason.

**Released lines.** The 0.8 line has no version 6 code (no
`src/archive/v6` at v0.8.5; it writes SQLite files), so neither fix
applies to it. v0.9.0-alpha.1, alpha.2 and alpha.3 have both defects:
the `rebased_from` condition on the open's directory sync and the cut
open through `Capped` are in each.

**Schedules shift.** Both fixes add file calls (a directory sync at every
writer open; extra reads after a cut open fails), so every seed runs a
different schedule after them. Seed 103 passes after the first fix alone
without reaching the case, so a pass of the original five is not by
itself evidence; the directed tests are.

**The sweep after both fixes.** At b0da473, the same configuration
(random profile, adversarial, in order, linear, seeds 0..1000, three
jobs): 998 pass, among them the five above. Seed 482, which a note
named, passes at c47bd32 and after the fixes. Two fail, 180 and
697, both passing at c47bd32, both with finding 3's message: 180 a
synced read, "record 19 after the newest index is a second index"; 697 a
plain read, "record 6 after the newest index is a second index". Traced
with `SIM_TRACE=1`: in 180 the reader's backward search reads
[8391472, 12585776) and takes the marker at 12381072, the writer then
appends an `Index` at [12381136, 12381992), and the forward chain from
the index at 10336704 reads onto it; in 697 the index the forward chain
reads onto, at [938192, 938616), is written during the reader's search
by the close of the old handle in a writer's `Reopen` operation, which is
killed at that write. That is finding 3's mechanism, which neither change
touches (`build` in `src/archive/v6/log.rs`); the schedules moved onto
it. It is a reader returning `Corrupt` for an undamaged file, as finding
4 was, and is not fixed here.

After review the reopen rule changed (above). At ff87bbb, the same
configuration with four jobs gives the same result: 998 pass, and 180
and 697 fail with the same messages. Traced again with `SIM_TRACE=1` at
ff87bbb, both runs read and write the same offsets as above: in 180 the
writer's `Index` at [12381136, 12381992) follows the reader's read of
[8391472, 12585776), and in 697 the writer's `Reopen` writes the close's
`Index` at [938192, 938616) and is killed there. The region layout in
the same configuration (`SIM_LAYOUT=regions`, seeds 0..1000, four jobs)
passes all 1000 at ff87bbb.

## The length-return case

A case left open by the zeros-after-the-log change (#118): a file's
length returning to a value a reader read before a punch (`truncate_tail`
then the record end; `write_zeros` in 1 MiB pieces; a truncate). The
filesystem counts a return whenever a length change lands on a length a
reader read and the file was punched since that read (`note_len`,
`src/archive/v6/sim/fs.rs`), across writer handles.

At 5632347, punch profile, adversarial, in-order, seeds 0..300 of the long
run, 289 passing runs: lengths decreased within a writer handle's life
2220 times (in every passing run) and at a writer's open in 263 runs; the
length returned to a value a reader read before a punch 98 times, in 72
runs. Reads by a handle opened before a return and made after it: 515
current, 0 stale, 16 `Evicted`, 0 `Corrupt`, 13 I/O errors. Random
profile, adversarial, in-order, seeds 0..10000, 9944 passing runs: 1817
returns in 1229 runs; reads after a return: 9358 current, 12 stale (among
them seeds 114 and 2404, not traced), 135 `Evicted`, 0 `Corrupt`, 179 I/O
errors. No reader was given a state outside the tree after a return.

## Mutation checks

`mutate.py <name>` applies one change. A sweep at 0fdca48, on an earlier
crash model, of seeds 0..600 in every mode and both profiles with `strict`
off caught only `no-rebase-dir-sync`. The sweeps miss the others because
the oracle cannot see what they break at the rates the sweeps reach: the
effect is a `Corrupt` that `strict` off accepts, a reader taking a log
that is older or that a later refresh replaces, which invariant 1 accepts
as a state of the tree, or a window (a kill in one commit, a power loss
before the next sync) that seeds rarely open. Each is caught by a directed
test that main passes and the mutation fails, run with `cargo test
--release --features test-support --lib <test>` after `mutate.py <name>`:

| Mutation | What it changes | Caught by |
| --- | --- | --- |
| `no-rebase-dir-sync` | no directory sync after a rebase's rename (§10.6) | the sweep (random profile, in-order, `SIM_LAX=1`, adversarial): seeds 13 and 15, where the file a dead writer left holds state 18, not the acknowledged state 20, and state 3, not 4. Main passes both; of seeds 0..602, main fails one (482, finding 5) and the mutation 38 |
| `no-open-sync` | the writer's open does not sync a last record a killed writer left unsynced (§2.4) | `sim::directed::a_record_a_killed_writer_left_unsynced_survives_a_power_loss_after_a_synced_read`: a writer killed in its first commit after opening a closed file, before any zeros; the next writer's open; a synced read before its first commit's sync takes the record as synced; a power loss loses it |
| `written-after-any-number` | `written_after` takes a record of any number | `sim::directed::an_open_restarts_when_a_failed_record_was_overwritten_by_two` (a writer's failed commit truncated and overwritten by a commit and its marker; `log::open` returns the log ending at the failed record), and `v6::tests::an_open_takes_a_log_whose_next_record_was_written_during_it` (a constructed image) |
| `no-step6-restart` | §4.2 step 6 never restarts | `v6::tests::a_reader_racing_a_punch_of_every_record_below_its_length_restarts`, `a_reader_racing_a_punch_that_keeps_the_first_head_restarts`, `a_log_ending_early_during_every_attempt_on_a_changing_file_is_evicted`, `an_open_takes_a_log_whose_next_record_was_written_during_it` |
| `no-punch-held` | punch while the length has not moved since an `Index` (§10.1) | `store::tests::a_writer_punches_nothing_until_the_length_moved_after_its_index` (a reader's held view reads every segment while the length cannot move), `v6::tests::an_open_on_a_full_volume_keeps_a_tail_it_cannot_cut_as_zeros` |
| `punch-held-any-crossing` | a held punch is released by any record crossing the length (§10.1) | `v6::tests::a_record_that_ends_at_a_length_left_earlier_does_not_release_a_punch` |

The four existing tests were found by applying each mutation and running
`cargo test --release --features test-support --lib archive::`. In
`an_open_restarts_when_a_failed_record_was_overwritten_by_two`,
`Archive::open` does not show the mutation: its first refresh
(`refresh_view`, `src/archive/store/mod.rs:311`) reads the last record's
12-byte tail, finds the failed record's tail gone and opens again. So the
mutation is reachable by a writer, and the store's refresh hides it from
an `Archive` reader in that case.

## How to run

- `cargo test --all-features` runs `smoke`, three bounded seed tests (one
  per mode), `a_seed_reproduces_its_run`, `fuzz_inputs_run`,
  `exhaustive_interleavings` (every interleaving with one preemption),
  `exhaustive_power_losses` (a power loss at every mutating call, every
  in-order crash image) and the directed cases.
- The long run: `docs/journal/2026-12-09-deterministic-io-simulation/run-seeds.sh <mode> <first> <count> [jobs]`,
  with `SIM_IN_ORDER=1`, `SIM_PUNCH=1`, `SIM_LAX=1` (no strict) and
  `SIM_STRICT_STALE=1` as options. A failure prints its seed; rerun one seed
  with `SIM_TRACE=1` to print every simulated call.
- Mutations: `python3 docs/journal/2026-12-09-deterministic-io-simulation/mutate.py <name>`;
  revert with `git checkout -- src/archive/v6/writer.rs src/archive/v6/log.rs`.
- Fuzzing: `fuzz/README.md` (`cargo +nightly fuzz run --features sim
  sim`). The target runs `sim::run_fuzz`, which keeps crash images in call
  order and does not fail on `Corrupt`, so findings 1, 3, 4 and 6 do not
  stop it; finding 5 does in adversarial mode, and finding 7 in every
  mode.
