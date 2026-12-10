---
status: open
opened: 2026-12-09
updated: 2026-12-09
---

# A deterministic simulation of the v6 log's file I/O

## Goal

Run the v6 writer and its readers against a simulated filesystem under a
scheduler that a seed controls, so that interleavings, kills, power losses
and I/O errors are chosen, checked against a model, and reproduced from the
seed. The fault hook (`src/archive/v6/fault.rs`) interrupts one call of one
writer; it cannot interleave a reader with the writer, choose what a power
loss keeps, or tear a write.

Code citations are `file:line` at this entry's branch, which starts from
4fb9615 and changes no production behaviour.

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
on dendro with default features, builds against this branch in release;
its `v6.patch` needed three hunks applied by hand, one of which fails on
4fb9615 too.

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
pending writes: a later sync does not make them durable, and a crash loses
them, unless they are written again. Reads still see their bytes (the page
cache keeps them). Pending metadata stays pending. A shrinking `set_len` to
a length inside an allocated block rewrites that block's bytes before the
new end (ext4's `ext4_block_truncate_page` and xfs's `xfs_truncate_page`
zero the rest of the block and dirty it), so a dropped write in the block
the writer truncates into is written again at the next sync.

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
| `Ext4Ordered` | a prefix in call order; a sync of a file with pending metadata (a growing or allocating write, a length change, a punch, a preallocation) commits the journal, so earlier directory operations are durable; a sync of a file whose pending writes overwrite allocated blocks commits nothing else | a write that allocated or extended lands whenever a later metadata operation does, and so does every earlier write in a sector it shares; others per sector; data past a length that did not commit is not kept |
| `Xfs` | a prefix; a sync of a file with pending metadata forces the log, as for ext4 | per sector; an extension survives only if all of its write landed; an allocated block whose write did not land reads as zeros |
| `Adversarial` | each on its own; directory operations only after a directory sync | per sector; the length a write extended survives on its own if part of the write landed |

The journal commit on a file sync follows `fdatasync`: ext4 waits on the
inode's `i_datasync_tid` and xfs forces the log only when the inode has
dirty fsync fields, so a sync after writes that overwrite allocated blocks
(most commit syncs since the zeros after the log, #118) commits no
directory operation. The review's list was a growing write, `SetLen`,
`Punch` and `Prealloc`; an allocating write is in it too, because the
block allocation is metadata `fdatasync` must commit.

`in_order` (`SimFs::set_in_order`) restricts every mode to a prefix of each
file's pending calls, with the write after the prefix optionally torn.
The bounded tests, the fuzz target and most of the long run use it, so
that finding 1, which needs an out-of-order image, does not fail them; it
fails 1 to 3 of 3000 out-of-order seeds in the long run.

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
- The v4/v5 conversion path and the registry's sidecars.
- Time. The writer's wall clock (`now_ns`) advances 1 ms per call inside a
  run, but `DURABLE_INTERVAL` (10 s) and the rebase deadline (5 s) use
  `Instant`. A run takes under a second, so `sync_if_due` never finds a
  sync due and a rebase never meets its deadline; the paths that depend on
  either are not exercised, and a run that took longer than 5 s of real
  time would not be deterministic.
- Memory pressure and `mmap`.

## Findings

Each finding fails on 4fb9615's code; none is fixed here. Seeds are for
`run-seeds.sh` (or the test binary's `seeds_from_env`) with the variables
named; "random" is the default profile and "punch" is `SIM_PUNCH=1`;
"in-order" is `SIM_IN_ORDER=1`. Every seed cited in this section, in the
long-run table and in the mutation table was rerun at commit 8e1e3cc
(whose library and simulation are as at 39f38f5) and failed with the
class given. Seeds recorded before a7a1b32, which changed the choice
stream, and before this entry's second round, which changed the crash
model, do not reproduce and are not cited.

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
   finds the end of the log at the marker. The first round of this entry
   kept or lost each write as a unit, which also produced that
   shared-sector image; such a device cannot, and the counts below
   replace the first round's. In both cases the open fails with `Corrupt` ("the record at offset N, which the log
   or the newest index's LiveRecords names, does not check"): the restart
   is raised at `src/archive/v6/log.rs:1105` with the marker's offset as
   damaged, because a record numbered past the end of the log checks, and
   `open_counting` returns `damaged_record` (`src/archive/v6/log.rs:406`)
   at `src/archive/v6/log.rs:387` once the restarts run out. This holds
   for every reader and every writer, so A is lost with the file. §2.4
   assumes a valid record followed by another valid record is whole on
   disk. Reproduction:
   `a_lost_marker_before_a_whole_commit_leaves_the_acknowledged_commit`
   (`#[ignore]`, fails): the marker at 992 crosses the boundary at 1024,
   its first sector is lost, its second sector and B land. The controls in
   `a_kept_marker_opens_after_a_power_loss` pass, among them the marker
   lost whole with B landing in every sector it does not share with the
   marker. Out-of-order seeds (no `SIM_IN_ORDER`): adversarial 541 (the
   marker at sector offset 504); ext4 and xfs 426 and 2269 (sector offset
   448) and 541. Counts in the long run: 1, 3 and 3 of 3000.
2. **A plain refresh can stop at a punched record after its view.**
   `append_forward` (`src/archive/store/mod.rs:911`) frames records after
   the view's end; when a punch removed a record there and some records were
   already framed, it returns the partial view, which misses commits
   acknowledged before the read began, until the next refresh. Traced in
   the first round on a seed recorded before a7a1b32; not re-traced. Not a
   wrong answer under invariant 1 (the view is an older state), so it is
   reported, not failed, by default. With `SIM_STRICT_STALE=1 SIM_LAX=1`,
   random in-order adversarial seeds 0..1008 fail 57 times on a stale
   plain read, among them seed 256; 0fdca48's model (the first round's)
   fails the same 57. Seed 20's stale read is a reader on the file a
   rebase renamed over the path, while the writer builds the next rebase's
   file; I have not traced it to a line, and I do not know how many of
   the 57 are this finding and how many are a reader's view across a
   rebase.
3. **An open whose search predates an appended index reports `Corrupt`.**
   The backward search reads its chunk; the writer then appends a marker and
   an `Index`; step 5's forward chain reads past the candidate onto both,
   and `build` rejects an index after the newest index as `Corrupt`
   ("record N after the newest index is a second index",
   `src/archive/v6/log.rs:1216`). No crash is needed. Random in-order seeds
   1334 (an open) and 8456 (a synced read), in all three modes.
4. **A synced read reopens over a capped file whose index was punched.**
   `open_view` with `synced` (`src/archive/store/mod.rs:391`) reopens over
   `Capped`, whose length is fixed. When the first open legitimately
   returned an older log (§4.2 step 6, `being_written`) and the writer
   punched that log's index meanwhile, the capped open cannot see a length
   change, falls back to an older index whose records were punched, and
   reports `Corrupt` with `damaged_record`'s message. Random in-order seeds
   39 and 433 in all three modes; most of the punch profile's failures.
   The first round said that 300 in-order seeds passed in each mode; that
   was false: seed 39 fails in-order in every mode.
5. **A create whose directory sync failed is never made durable.**
   `create_in` (`src/archive/v6/writer.rs:463`) returns the error after the
   rename; a retry gets `AlreadyExists`; `ArchiveMut::open` syncs the
   directory only for a rebased file (the `if` at
   `src/archive/v6/writer.rs:1106`), so acknowledged commits are lost with
   the file at the next power loss in `Adversarial` mode. In the ext4 and
   xfs modes the first commit's sync commits the journal, because that
   commit grows the file with the zeros after the log, so the rename is
   durable from then on; the long run found no such failure in either.
   Random in-order adversarial seeds 770 (an open finds no file) and 5310
   (the file a dead writer left is gone); punch in-order adversarial 35 and
   486.
6. **Open's damage rule fires on two different punched-index fallbacks.**
   `open_counting` (`src/archive/v6/log.rs:363`) reports damage when two
   consecutive attempts restart on the same record with different lengths.
   In punch-profile seed 159, attempt 1 restarts on record 560 (punched
   under it); attempt 2's newest index (7135096) is punched under it too,
   so it falls back to the first index and stops at 560 again; the next
   attempt would have found the new index. Traced in the first round on a
   seed number that has since changed; punch in-order seeds 93 and 159 fail
   with the same message from an open in all three modes. Random in-order
   seed 4456 fails with it too, an open racing a writer's open that
   truncated a dead writer's tail and then punched; not traced.
7. **A sync marker dropped by a failed sync stays in the log.** New in
   this round, once a failed sync drops its writes. The marker of commit A
   is written after A's sync. The next commit's sync fails, and the
   writeback marks the marker's pages clean without writing them. The
   writer truncates to the end of its log (`truncate_tail`,
   `src/archive/v6/writer.rs:1195`, from `append_moving`'s error path at
   `src/archive/v6/writer.rs:1317`), which keeps the marker, and syncs; the
   next commits are written after the marker and synced. Nothing writes the
   marker again unless it lies in the block the truncate cuts into, whose
   rest the truncate zeroes and rewrites; in seed 4291 that rewrite's sync
   failed too. At the next power loss the marker's bytes are what the disk
   held before (zeros), and the log the writer acknowledged commits in
   does not open: `verify` reports "the bytes from offset N to N+64, before
   the end of the log, are not a record" (random in-order seed 4291), the
   open fails with `damaged_record`'s message (random in-order seed 488),
   or a reader finds a state that lost an acknowledged commit (punch
   in-order seed 63). Counts: 2 of 10,000 random in-order seeds per mode,
   about 57 of 5000 punch in-order seeds (ten times the write-failure
   rate). In the adversarial runs every seed in these classes had a failed
   sync that dropped a 64-byte write before the violation (checked by
   tracing each). This needs a writeback error that a later write does not
   meet again, as on a device with a transient error; the model does not
   say what the failed writeback left on the device (see What is not
   covered).

Findings 3, 4 and 6 return `Corrupt` to a reader while a writer works,
which invariant 1 allows; the oracle never saw a wrong row or byte.
Findings 1, 5 and 7 lose acknowledged commits.

## The long run

Against this branch's library code (4fb9615's) and the simulated
filesystem at 39f38f5, `strict` on, one 16-core machine, each
configuration split into 14 shards run in parallel, the nine
configurations one after another: 54,000 seeds in 12 minutes 46 seconds.
The random profile with in-order images, seeds 0..10000 per mode; the
punch profile with in-order images, 0..5000 per mode; the random profile
with out-of-order images, 0..3000 per mode. Failures by the first
violation, one run each (rerun a seed with `run-seeds.sh <mode> <seed> 1`
and the same variables):

| Run | Failed | Classes (example seeds) |
| --- | --- | --- |
| random, adversarial | 43 of 10000 | finding 4, 23 (39, 433); finding 3, 9 (1334, 8456); finding 5, 7 (770, 5310); finding 7, 2 (488, 4291); finding 6's message from an open, 1 (4456); synced read "no record after the header leads back to an index", 1 (3980, not traced) |
| random, ext4 | 34 of 10000 | finding 4, 21; finding 3, 9; finding 7, 2; 4456; 3980 (the same seeds as adversarial) |
| random, xfs | 34 of 10000 | the same as ext4 |
| punch, adversarial | 229 of 5000 | finding 4, 82 (1, 39); finding 5, 44 (35, 486); finding 6's message from an open, 33 (93, 159); finding 7, 54 (`verify` 213, 214; dead writer's file 54, 280; lost commit 63; a blob that does not check 919); finding 3, 8 (1032, 3834); plain read `Corrupt` with finding 6's message, 8 (2094, 3949, not traced) |
| punch, ext4 | 187 of 5000 | the adversarial classes without finding 5 |
| punch, xfs | 187 of 5000 | the same as ext4 |
| out of order, adversarial | 6 of 3000 | finding 4, 3 (39, 1510); finding 5, 2 (770, 1409); finding 1, 1 (541) |
| out of order, ext4 | 8 of 3000 | finding 4, 5; finding 1, 3 (426, 541, 2269) |
| out of order, xfs | 9 of 3000 | finding 4, 6; finding 1, 3 (426, 541, 2269) |

No run reported a read returning rows or bytes no commit made, a hang, or
a panic. Compared with the first round's run: finding 1 fell from 48 to
52 of 3000 out-of-order seeds to 1 to 3, because the sector model removes
the shared-sector case; finding 5 no longer appears in ext4 and xfs,
because their file syncs commit the directory only with metadata, which
the first commit has; finding 7 is new, from failed syncs that drop their
writes. The first round's out-of-order `verify` failures (2515, 2414 at
that model) no longer occur. Two classes are not traced: the synced read
that finds no record leading back to an index, and the punch profile's
plain-read `Corrupt`.

## The length-return case

The case the review of the zeros-after-the-log change left open: a file's
length returning to a value a reader read before a punch (`truncate_tail`
then the record end; `write_zeros` in 1 MiB pieces; a truncate). The
filesystem counts a return whenever a length change lands on a length a
reader read and the file was punched since that read (`note_len`,
`src/archive/v6/sim/fs.rs`), across writer handles.

Punch profile, adversarial, in-order, seeds 0..300 of the long run, 285
passing runs: lengths decreased within a writer handle's life 2213 times
(in every passing run) and at a writer's open in 258 runs; the length
returned to a value a reader read before a punch 89 times, in 70 runs.
Reads by a handle opened before a return and made after it: 428 current,
1 stale (seed 124, not traced), 18 `Evicted`, 0 `Corrupt`, 9 I/O
errors.
No reader was given a state outside the tree after a return. In the random
profile the counter stayed 0.

## Mutation checks

`mutate.py <name>` applies one change. The first round swept seeds 0..600
in every mode and both profiles with `strict` off, and only
`no-rebase-dir-sync` was caught. The sweeps miss the others because the
oracle cannot see what they break at the rates the sweeps reach: the
effect is a `Corrupt` that `strict` off accepts, a reader taking a log
that is older or that a later refresh replaces, which invariant 1 accepts
as a state of the tree, or a window (a kill in one commit, a power loss
before the next sync) that seeds rarely open. Each is caught by a
directed test that main passes and the mutation fails, run with
`cargo test --release --features test-support --lib <test>` after
`mutate.py <name>`:

| Mutation | What it changes | Caught by |
| --- | --- | --- |
| `no-rebase-dir-sync` | no directory sync after a rebase's rename (§10.6) | the sweep (random profile, in-order, `SIM_LAX=1`, adversarial): seed 14, "the writer could not open the archive in 30 tries"; seed 15, the file a dead writer left holds state 3, not the acknowledged state 4. Main passes both; of seeds 0..602, main fails one (488, finding 7) and the mutation 38 |
| `no-open-sync` | the writer's open does not sync a last record a killed writer left unsynced (§2.4) | `sim::directed::a_record_a_killed_writer_left_unsynced_survives_a_power_loss_after_a_synced_read`: a writer killed in its first commit after opening a closed file, before any zeros; the next writer's open; a synced read before its first commit's sync takes the record as synced; a power loss loses it |
| `written-after-any-number` | `written_after` takes a record of any number | `sim::directed::an_open_restarts_when_a_failed_record_was_overwritten_by_two` (a writer's failed commit truncated and overwritten by a commit and its marker; `log::open` returns the log ending at the failed record), and `v6::tests::an_open_takes_a_log_whose_next_record_was_written_during_it` (a constructed image) |
| `no-step6-restart` | §4.2 step 6 never restarts | `v6::tests::a_reader_racing_a_punch_of_every_record_below_its_length_restarts`, `a_reader_racing_a_punch_that_keeps_the_first_head_restarts`, `a_log_ending_early_during_every_attempt_on_a_changing_file_is_evicted`, `an_open_takes_a_log_whose_next_record_was_written_during_it` |
| `no-punch-held` | punch while the length has not moved since an `Index` (§10.1) | `store::tests::a_writer_punches_nothing_until_the_length_moved_after_its_index` (a reader's held view reads every segment while the length cannot move), `v6::tests::an_open_on_a_full_volume_keeps_a_tail_it_cannot_cut_as_zeros` |
| `punch-held-any-crossing` | a held punch is released by any record crossing the length (§10.1) | `v6::tests::a_record_that_ends_at_a_length_left_earlier_does_not_release_a_punch` |

The four existing tests were found by applying each mutation and running
`cargo test --release --features test-support --lib archive::` (round
two). In `an_open_restarts_when_a_failed_record_was_overwritten_by_two`,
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
- Fuzzing: `fuzz/README.md` (`cargo +nightly fuzz run sim`). The target
  runs `sim::run_fuzz`, which keeps crash images in call order and does not
  fail on `Corrupt`, so findings 1, 3, 4 and 6 do not stop it.
