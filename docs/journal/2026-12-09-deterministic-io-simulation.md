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
4fb9615.

## What is simulated

**The seam.** `sys::Handle` (`src/archive/v6/sys.rs`) is `std::fs::File`
without `test-support`. With it, `Handle` is an enum of a real `File` or a
`SimFile`, and every leaf call in `sys.rs` (open, read, write, write zeros,
sync, set_len, punch, preallocate, `SEEK_DATA`/`SEEK_HOLE`, lock, rename,
remove, directory sync) dispatches on it. A path under `/dendro-sim/<id>/`
names a simulated file. The writer, the store, the registry and the convert
cache take a `Handle`, so the production build is the same code with
`Handle = File`. The Gate 2 bench (`docs/journal/2026-11-18-single-file-log-container/gate2`),
which depends on dendro with default features, builds against this branch
in release; its `v6.patch` needed three hunks applied by hand, one of
which fails on 4fb9615 too.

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
rename, remove) are pending until the directory is synced. A full volume
(`set_free_blocks`) fails a write that needs a new block with `ENOSPC`; in
`FullVolume::Apfs` a growing or shrinking `set_len` fails too and a punch of
allocated blocks frees them, as measured on APFS. Any call can fail with
`EIO`; a write can be short; a write larger than two sectors can be split at
a sector so a reader sees part of it. Process kills mark a pid dead: its
descriptors fail with `EIO` and its locks are released, and the page cache
(the current image) is kept.

**Crash semantics** (`SimFs::crash`). A power loss builds each inode from its
synced image plus the pending operations its mode keeps, chosen by the
chooser:

| Mode | Metadata (length, punch, rename, create, remove) | Data writes |
| --- | --- | --- |
| `Ext4Ordered` | a prefix in call order; a sync of any file commits the journal, so earlier directory operations are durable | a write that allocated or extended survives whenever a later metadata operation does; others each on their own, torn at 512-byte sectors |
| `Xfs` | a prefix; a sync forces the log as for ext4 | an extension survives only with its write; an allocated block whose write did not land reads as zeros |
| `Adversarial` | each on its own; directory operations only after a directory sync | each on its own, torn at sectors |

`in_order` (`SimFs::set_in_order`) restricts every mode to a prefix of each
file's pending calls, with the last kept write optionally torn. It exists
because finding 1 fails most out-of-order seeds; with it the other findings
are reachable.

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

## What is not covered

- Multiple writer processes racing for the lock: one writer task only.
- Rebase into a different directory, symlinked paths, and the
  `rebased_dir_path` resolution.
- Network filesystems, Windows, and wasm `open_bytes` (no file I/O).
- Reads that see a torn page within a sector, and reordering of a single
  write's sectors without a crash (a reader sees a split write in two
  sector-aligned pieces only).
- The v4/v5 conversion path and the registry's sidecars.
- Time. The writer's wall clock (`now_ns`) advances 1 ms per call inside a
  run, but `DURABLE_INTERVAL` (10 s) and the rebase deadline (5 s) use
  `Instant`. A run takes under a second, so `sync_if_due` never finds a
  sync due and a rebase never meets its deadline; the paths that depend on
  either are not exercised, and a run that took longer than 5 s of real
  time would not be deterministic.
- Memory pressure and `mmap`.

## Findings

Each finding fails on 4fb9615's code; none is fixed here.

1. **A lost sync marker before a whole commit is reported as damage.**
   Commit A is synced and acknowledged; its sync marker is written without a
   sync of its own (§2.4); commit B is written; the power fails before B's
   sync. POSIX lets B's write survive and the marker's be lost. Open then
   fails with `Corrupt` ("the record at offset 784, which the log or the
   newest index's LiveRecords names, does not check"), raised at
   `src/archive/v6/log.rs:1104` because a record numbered past the end of
   the log checks, for every reader and every writer: A is lost with the
   file. §2.4 assumes a valid record followed by another valid record is
   whole on disk. Reproduction:
   `a_lost_marker_before_a_whole_commit_leaves_the_acknowledged_commit`
   (`#[ignore]`, fails); the three other combinations of the two writes
   pass in `a_kept_marker_opens_after_a_power_loss`. Seeds without
   `in_order` that fail: adversarial 115, 168, 194, 241, 318 of 0..400;
   ext4 two of 0..300 and xfs about eight of 0..300 (not each traced). With
   `in_order`, 300 seeds in each mode passed.
2. **A plain refresh can stop at a punched record after its view.**
   `append_forward` (`src/archive/store/mod.rs:911`) frames records after
   the view's end; when a punch removed a record there and some records were
   already framed, it returns the partial view, which misses commits
   acknowledged before the read began, until the next refresh. Seen in
   adversarial in-order seeds 41, 64, 79, 224, 256, 293 of 0..300 with
   `strict_stale`; seed 41 traced. No length return was involved. Not
   a wrong answer under invariant 1 (the view is an older state), so it is
   reported, not failed, by default.
3. **An open whose search predates an appended index reports `Corrupt`.**
   The backward search reads its chunk; the writer then appends a marker and
   an `Index`; step 5's forward chain reads past the candidate onto both,
   and `build` rejects an index after the newest index as `Corrupt`
   ("record 66 after the newest index is a second index",
   `src/archive/v6/log.rs:1216`). No crash is needed. Seed 212 of the
   random profile (all three modes, in-order).
4. **A synced read reopens over a capped file whose index was punched.**
   `open_view` with `synced` (`src/archive/store/mod.rs:391`) reopens over
   `Capped`, whose length is fixed. When the first open legitimately
   returned an older log (§4.2 step 6, `being_written`) and the writer
   punched that log's index meanwhile, the capped open cannot see a length
   change, falls back to an older index whose records were punched, and
   reports `Corrupt`. Seed 222 of the random profile (adversarial); most
   of the punch profile's failures (synced reads in seeds 4, 6, 45, 47,
   121, 149, 176, 204 of 0..300) are this message.
5. **A create whose directory sync failed is never made durable.**
   `create_in` (`src/archive/v6/writer.rs:463`) returns the error after the
   rename; a retry gets `AlreadyExists`; `ArchiveMut::open` syncs the
   directory only for a rebased file (`src/archive/v6/writer.rs:1102`),
   so acknowledged commits are lost with the file at the next power loss
   in `Adversarial` mode (ext4 and xfs commit the directory with any file
   sync). Punch profile, adversarial, seeds 35 and 486 of 0..600 (seed 486:
   create's directory sync fails, state 1 is acknowledged, a power loss
   removes the file).
6. **Open's damage rule fires on two different punched-index fallbacks.**
   `open_counting` (`src/archive/v6/log.rs:364`) reports damage when two
   consecutive attempts restart on the same record with different lengths.
   In punch-profile seed 159, attempt 1 restarts on record 560 (punched
   under it); attempt 2's newest index (7135096) is punched under it too,
   so it falls back to the first index and stops at 560 again; the next
   attempt would have found the new index. Punch-profile seed 30 (a plain
   read) is not traced.

Findings 3, 4 and 6 return `Corrupt` to a reader while a writer works,
which invariant 1 allows; the oracle never saw a wrong row or byte.

## The long run

Against this branch's code (the library as at 4fb9615), `strict` on, 28
minutes on one machine, 14 runs in parallel: the random profile with
in-order images, seeds 0..10000 per mode; the punch profile with in-order
images, 0..5000 per mode; the random profile with out-of-order images,
0..3000 per mode. Failures by the first violation's message, one run each
(rerun a seed with `run-seeds.sh <mode> <seed> 1` and the same variables):

| Run | Failed | Classes (example seeds) |
| --- | --- | --- |
| random, adversarial | 39 of 10000 | finding 4, 21 (synced read); finding 3, 8 (1334, 8456); finding 5, 7 (770, 1409, 9347) |
| random, ext4 | 30 of 10000 | finding 4, 19 (39, 433, 840); finding 3, 8; one synced read "no record after the header leads back to an index" (3980, not traced); one open `Corrupt` on a record that does not check |
| random, xfs | 30 of 10000 | the same classes as ext4 |
| punch, adversarial | 174 of 5000 | finding 4, 81; open `Corrupt` on a record that does not check (finding 6), 32; finding 5, 44; plain read `Corrupt`, 9 (not traced) |
| punch, ext4 | 130 of 5000 | finding 4, 83; finding 6, 30 (93, 159, 378); plain read `Corrupt`, 9 (3834, 3949, 4191, not traced); finding 3, 7 |
| punch, xfs | 130 of 5000 | the same classes as ext4 |
| out of order, adversarial | 62 of 3000 | finding 1, 48 (the file a dead writer left does not open); invariant 5, `verify` "the bytes from offset N ... are not a record and not punched", 1 (2515, not traced); the in-order classes |
| out of order, ext4 | 65 of 3000 | finding 1, 50; invariant 5, 1 (2414, not traced) |
| out of order, xfs | 73 of 3000 | finding 1, 52 (43, 51, 90) |

No run reported a read returning rows or bytes no commit made, a hang, or
a panic. The two untraced classes (the synced read that finds no record
leading to an index, and `verify` rejecting bytes before the end of the
log after an out-of-order crash) are open; the second is probably finding
1's torn-marker case seen by `verify`, which I have not checked.

## The length-return case

The case the review of the zeros-after-the-log change left open: a file's
length returning to a value a reader read before a punch (`truncate_tail`
then the record end; `write_zeros` in 1 MiB pieces; a truncate). The
filesystem counts a return whenever a length change lands on a length a
reader read and the file was punched since that read (`note_len`,
`src/archive/v6/sim/fs.rs`), across writer handles.

Punch profile, adversarial, in-order, seeds 0..300, 284 passing runs:
lengths decreased within a writer handle's life 2196 times (in every run)
and at a writer's open in 263 runs; the length returned to a value a reader
read before a punch 105 times, in 69 runs. Reads by a handle opened before
a return and made after it: 448 current, 0 stale, 14 `Evicted`, 0
`Corrupt`, 13 I/O errors. No reader was given a wrong state after a return.
In the random profile the counter stayed 0.

## Mutation checks

`mutate.py <name>` applies one change; each sweep ran seeds 0..600 in every
mode, in both profiles, with in-order images and `strict` off (so a
`Corrupt` does not fail a run; with it on, main fails a few percent of
punch-profile seeds through findings 3, 4 and 6, and a mutation only moves
which seeds those are). A mutation counts as caught by a seed that fails
with it, passes without it, and reports a different violation from main's.

| Mutation | What it changes | Caught | Seed and violation |
| --- | --- | --- | --- |
| `no-rebase-dir-sync` | no directory sync after a rebase's rename (§10.6) | yes | random profile, adversarial seed 14: "the writer could not open the archive in 30 tries: ... was replaced 3 times while opening it for writing"; ext4 and xfs seed 472, the same; adversarial seed 61 (strict run): the file a dead writer left holds state 15, not the acknowledged state 19 |
| `no-open-sync` | the writer's open does not sync a last record a killed writer left unsynced (§2.4) | no | punch-profile adversarial seed 384 fails, but with finding 5's message at a seed shifted by the change; a strict-mode catch (seed 220) was the oracle error fixed in 9b1b6de |
| `no-step6-restart` | §4.2 step 6 never restarts | no | punch-profile adversarial seed 405 fails with finding 5's message; strict runs fail seeds 73, 118, 210 with `Corrupt`, the class main already fails with |
| `punch-held-any-crossing` | a held punch is released by any record crossing the length (§10.1) | no | strict punch-profile seeds 2, 101, 786, 809, 861 fail with the `Corrupt` of finding 4, which main shows at other seeds |
| `no-punch-held` | punch while the length has not moved since an `Index` (§10.1) | no | — |
| `written-after-any-number` | `written_after` takes a record of any number | no | — |

One of the six is caught. Four of the other five (`no-step6-restart`,
`written-after-any-number`, `no-punch-held`, `punch-held-any-crossing`)
guard a reader's open against a concurrent punch or length change. They
need a reader to open across a specific window (for example an `Index`
written, its extension failed, a punch), and when a run hits the window the
reader gets `Corrupt`, `Evicted` or an older state, which main already
returns there (findings 2, 4 and 6). `no-open-sync` needs a writer killed
after a commit's write and before its sync, a reopen, and a power loss
before the next sync. A directed scenario for each, with the window forced
and the expected outcome fixed, is the next step; random scheduling at
these rates does not separate them from main.

## How to run

- `cargo test --all-features` runs `smoke`, three bounded seed tests (one
  per mode), `a_seed_reproduces_its_run`, `exhaustive_interleavings` (every
  interleaving with one preemption) and `exhaustive_power_losses` (a power
  loss at every mutating call, every in-order crash image).
- The long run: `docs/journal/2026-12-09-deterministic-io-simulation/run-seeds.sh <mode> <first> <count> [jobs]`,
  with `SIM_IN_ORDER=1`, `SIM_PUNCH=1`, `SIM_LAX=1` (no strict) and
  `SIM_STRICT_STALE=1` as options. A failure prints its seed; rerun one seed
  with `SIM_TRACE=1` to print every simulated call.
- Mutations: `python3 docs/journal/2026-12-09-deterministic-io-simulation/mutate.py <name>`;
  revert with `git checkout -- src/archive/v6/writer.rs src/archive/v6/log.rs`.
- Fuzzing: `fuzz/README.md` (`cargo +nightly fuzz run sim`).
