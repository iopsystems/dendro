---
status: open
opened: 2026-12-17
updated: 2026-12-17
---

# The length never decreases within a writing handle's life

## Goal

A reader's open (FORMAT-v6.md §4.2 step 6) and refresh (§12.1) take an
unchanged length to mean an unchanged file. The model-checking entry's
finding 4 (`2026-12-09-model-checking-the-v6-protocol.md`) shows the length
coming back to a value a reader read, with a punch in between, by three
paths that held at fd6b25f: (c) a failed sync whose cleanup truncates the
file and records that refill it to the old length, (d) a killed writer and
the next writer's open, which truncates the zeros after the log, and (e) a
close that truncates the zeros. The owner's decision, 2026-12-17: guard
first, with a stamp in the format only if the guard does not close a path.
The guard is the rule that a writing handle, after its open, never takes
the length down.

## Decision

**The length never decreases within a handle's life** (FORMAT-v6.md §10.1).
After its open, a writing handle that keeps zeros ahead of its log never
truncates. Where it truncated it now overwrites the bytes after the log
with zeros (skipping blocks that read as zeros) and syncs:

- the cleanup of a failed append (`clean_tail` in `src/archive/v6/writer.rs`,
  called from the append's error path, the next append, an empty commit,
  the idle sync check and the sync marker's cleanup);
- the close (`close_in_place`), which then punches the zeros, so a closed
  file is its log followed by up to about 8 MiB of punched zeros.

A failed zero write or sync leaves the cleanup owed, and the next call
tries again. Nothing falls back to a truncate: a truncate is the thing
that brings the length back. The full-volume fallback that truncated when
a zero write failed (1532d0a) is gone for these handles; an overwrite of
allocated blocks needs no free block, and the close punches after the sync,
since on APFS a punch before the sync made the sync fail with `ENOSPC`.

Not changed: the writer's open still truncates the file to its log before
it builds its record table (`adopt_locked`), and a handle that keeps no
zeros ahead of its log (in-memory, not durable, index at close only)
truncates as before. Readers do not change.

Why the guard and not a stamp first: the guard needs no format change and
removes the two in-life paths, (c) and (e), outright. Path (d) does not
pass through a living handle, so the guard cannot reach it; see "Path (d)"
below.

## Commits

- 3818ab2, the writer: `keeps_len`, `clean_tail` (renamed from
  `truncate_tail`), the close, the release of preallocation after a
  rebase, tests per path, the simulation's invariant 7, the model's
  `KeepLen` and `OpenKeepLen`.
- fe545e1, FORMAT-v6.md and CHANGELOG.md.
- 1ea3aa9, the store's reader tests: a test-only fault knob,
  `truncate_tail`, builds the truncated images readers still meet (from an
  open, or from a writer before this change).
- 5139545, the integration tests that assumed a close or a failed
  append's cleanup cuts the file to its log.

## Model

`spec/tla/V6.tla` has two new constants. `KeepLen` (on in every config the
generator writes) makes a handle that extends ahead zero the tail of a
failed append and at close instead of truncating, and makes the zero write
fail only where a truncate or extension could (`ZeroFail`). `OpenKeepLen`
(off except in one config) makes the writer's open keep the length too.
With `KeepLen` off the model is the one the finding-4 runs used, so the
`mut_nokeeplen_*` configs are those runs and their results stand.

Runs at this entry's model, 4 workers each, four at once, on a shared
machine (load 150 to 200), so the times say nothing about the model:

| Config | Path | Result | Distinct states | Generated | Time |
| --- | --- | --- | --- | --- | --- |
| `f4_zeros_fullvolume` | (e) | pass, run to the end, depth 66 | 25,311,040 | 50,204,417 | 1 h 06 min |
| `f4_zeros_faults` | (c), `NoCorrupt` and `ViewsSound` | pass, run to the end, depth 81, with `FixSecondIndex` counting its restart as changed (below); with the earlier form, `NoCorrupt` in 46 states, 35,477,294 distinct, 1 h 50 min | 37,083,164 | 72,089,426 | 42 min 36 s |
| `f4_zeros_faults_views` | (c), `ViewsSound` only | stopped at the 75-minute limit, no violation, last sample at depth 29 (the old counterexample has 26 states), 1,688,415 queued | 9,960,546 | 18,890,889 | 75 min |
| `zeros_fullvolume_faults` | (c) on a full volume, `NoPowerView` | stopped at the 75-minute limit, no violation, last sample at depth 28 (the old counterexample has 26 states), 10,821,015 queued | 49,368,091 | 94,223,797 | 75 min |
| `f4_zeros_reopen` | (d) | `NoCorrupt`, 24 states, the same path as before | 2,762,969 | 4,628,672 | 21 min 15 s |
| `f4_zeros_reopen_openkeeplen` | (d) with the open keeping the length | stopped at 65 minutes, no violation, last sample at depth 28, 1,562,719 queued | 7,556,988 | 13,606,986 | 65 min |

At fd6b25f's model (now the `mut_nokeeplen_*` configs) the first five rows
gave counterexamples of 29, 26, 26, 26 and 24 states, after 6.4, 4.3, 4.6,
66.2 (1 h 14 min) and 3.0 million states (the model-checking entry's
results table). `f4_zeros_faults` checks
`ViewsSound` too, over the same states as `f4_zeros_faults_views`.

**`f4_zeros_faults` reaches finding 1 through the kept length.** Trace
`spec/tla/traces/zeros-keeplen-second-index-restarts-corrupt.txt`. The
length never decreases in it and nothing is punched, so it is not finding
4. The log is the header, an Index and a commit, with zeros to 6 cells. The
writer writes an Index into the zeros after the commit, and its sync fails.
The cleanup zeros it at the same length, the writer writes the next Index
at the same offset, and that sync fails too, three times. Each time, the
reader's walk frames the new Index after the newest one, a second index.
The configs run with `FixSecondIndex`, finding 1's candidate fix, which
restarts naming no damaged record but does not count the attempt as one
during which the file changed. The reader's last three attempts all read
6 cells and end at the same candidate, so `open_counting`'s restart limit
finds the last two equal and reports `Corrupt`. On the model before this
change, the cleanup's truncate moved the length between attempts, the
attempts differed, and the limit gave `Evicted`; `zeros_faults` passed
on that model, run to the end (30,356,220 distinct states, depth 74).

In the code, finding 1 is still open, so the first such attempt already
reports `Corrupt`, with or without this change. What the trace shows is
about finding 1's fix: with the length kept, a fix that only restarts is
not enough. The fix must count the second-index restart as a changed
attempt, as finding 8's fix does for a record replaced at one length.
The model's `FixSecondIndex` now does that (`Build` returns "changed",
which `OBuild` passes to `Outer` as a changed attempt). With it,
`f4_zeros_faults` runs to the end with no violation (37,083,164 distinct
states, depth 81, 42 min 36 s, with one other TLC run on the machine): it
checks `NoCorrupt`, `ViewsSound` and every other invariant, so path (c) is
closed in the model, given that form of finding 1's fix. The change only
turns a restart-limit `Corrupt` into `Evicted`, so a config that passed
with the earlier form passes with this one.

`zeros_faults`, the same config with `FixLenRepeat` on, was not rerun; the
oracle only adds failures to the reader's length check, so I expect it to
pass as `f4_zeros_faults` does.

## Simulation

The simulated filesystem counts every shrink of a length: within a
writing handle's life (`len_decreases_in_life`) or by a writer's open
(`len_decreases_at_open`). Invariant 7 (`src/archive/v6/sim/harness.rs`)
fails a run with any shrink within a life. A return (`len_returned_after_punch`)
is counted when a length comes back to a value a reader read before a
punch; a crash clears the set of values read (`src/archive/v6/sim/fs.rs`,
`crash`), so every counted return follows a shrink.

Sweeps, adversarial mode, in-order images, `strict` on; "main" is the
binary at fd6b25f, "guard" at 3818ab2:

| Profile, seeds | Build | Passing runs | Shrinks in a life | Shrinks at open | Returns | Reads after a return: current, stale, `Evicted`, `Corrupt`, I/O error |
| --- | --- | --- | --- | --- | --- | --- |
| punch, 0..300 | main | 290 | 2388 | 1102 | 113 | 665, 5, 19, 0, 11 |
| punch, 0..300 | guard | 293 | 0 | 1599 | 35 | 177, 1, 3, 0, 2 |
| random, 0..10000 | main | 9953 | 32169 | 55926 | 1975 | 9789, 26, 95, 0, 180 |
| random, 0..10000 | guard | 9958 | 0 | 83245 | 1105 | 5239, 17, 106, 0, 162 |

Counts are summed over the passing runs. Stale reads after a return are in
seeds 157, 183 and 261 (punch, main), 125 (punch, guard), 18 seeds of the
random profile on main, and 461, 866, 1134, 1608, 2876, 5256, 5761, 5992,
7486 and 9914 (random, guard). The machine was shared with model checking
and other jobs; a seed replays its run whatever the load
(`a_seed_reproduces_its_run`).

With the guard, every shrink in both profiles is a writer's open, so every
return, and every read after one, follows an open's truncate: path (d).
Seed 5761 (random, no crash, 14 shrinks, one return, one stale read after
it) traced with `SIM_TRACE=1`: of the 14 `set_len` calls that shrink a
file, six are the opens of writer processes 4 to 9 truncating the zeros to
the log, and eight are the second half of `release_past`
(`src/archive/v6/sys.rs`), which frees preallocated blocks by growing the
file a byte and cutting it back, in an open or in a rebase's writer on its
new file before the rename. Punch seed 125 (no crash, 7 shrinks, all at open, three
returns, one stale read after a return) likewise. The stale reads after a
return are stale views (invariant 1 accepts them as states of the tree);
none is `Corrupt`.

Failed runs: every failure in the guard's sweeps has the message of a
finding the simulation entry already lists (findings 3, 4 and 5, finding
6's message, and the missing file of invariants 1 and 5), and none is
invariant 7. Main fails 10 punch and 47 random seeds with the same
messages; the guard fails 7 and 42, different seeds, since its calls
change each seed's schedule.

Seeds 114 and 2404 (random, adversarial, in-order), the two stale reads
after a return the simulation entry left untraced: at fd6b25f neither
has a return (`len_returned_after_punch` 0) and every read is current, so
neither reproduces at the base; the library's calls changed since they were
recorded, which changes each seed's schedule.

## Mutation checks

`docs/journal/2026-12-09-deterministic-io-simulation/mutate.py`:

| Mutation | What it changes | Caught by |
| --- | --- | --- |
| `clean-tail-truncates` | `clean_tail` truncates as before (the guard is off) | every per-path test in `src/archive/v6/tests.rs`: `a_failed_commits_cleanup_keeps_the_length`, `the_next_append_retries_the_cleanup_and_keeps_the_length`, `an_empty_commit_retries_the_cleanup_and_keeps_the_length`, `the_idle_sync_check_retries_the_cleanup_and_keeps_the_length`, `a_failed_sync_markers_cleanup_keeps_the_length`, `a_close_after_a_failed_cleanup_keeps_the_length`, `a_close_keeps_the_length_and_punches_the_zeros`; and the simulation's bounded seed tests and exhaustive runs by invariant 7 |
| `release-at-close-after-rebase` | a rebase's handle releases the preallocation after its log, so the length drops | `a_rebased_handle_extends_ahead_of_its_log` |

Each was applied, the tests run with `cargo test --release --features
test-support --lib archive::`, and reverted.

## Path (d)

The guard does not close (d). TLC on `f4_zeros_reopen` with `KeepLen`
gives the same `NoCorrupt` counterexample in 24 states: the writer punches
and is killed; the next writer's open truncates the zeros back to the
length a reader read; the reader's attempt reports `Corrupt` on an
unchanged length. The simulation's stale reads after a return all follow
an open's truncate.

Two ways to close it, neither landed; the owner decides:

- The open keeps the length as well (`OpenKeepLen`, no format change). The
  model run `f4_zeros_reopen_openkeeplen` is in the table above. Cost:
  each session that writes an `Index` moves the length at least a block
  past the largest it found, so the apparent size grows with every session
  until a rebase writes a new file; and "a session that appends nothing
  leaves the file as it was" becomes "keeps its length". Allocation does
  not grow: the zeros are punched.
- A stamp read with the length, under a feature bit (§14.6): see the
  constraints below.

Or document (d) as a residual case (FORMAT-v6.md §4.2 "Two further
residual cases" already describes it): it needs a killed writer, a reader
that read the length during that writer's life, a punch, and a log that
ends at exactly that length, one offset in about a million per extension
step.

A stamp cannot go in the header of an existing file. §14.6 (#149) makes
the header's reserved fields zero for every 6.0 reader, which refuses a
file with any of them non-zero, and lets a feature bit be set only in the
header of a new physical file, since the header is written once and a
reader does not re-read it before reading forward. So a stamp that the open
changes would need a feature bit set at create or rebase, a field outside
the header record at a fixed offset (a rewrite of the header record in
place risks a torn header, and a file whose header does not check cannot
be opened), and readers that
read it with every length (§4.2 steps 1 and 6, §12.1). Files without the
bit, among them every file written by 0.9.0-alpha.1 to alpha.3, keep (d)
until a rebase moves them to a new file.

## Text

FORMAT-v6.md §2.4, §4.2, §4.4, §7, §8.1, §10.1, §10.5, §12.1 and §12.3 say
what a writing handle does now. `CHANGELOG.md` has an `[Unreleased]` entry.

## What this did not check

- The cost of the closed file's zeros to a reader's open: the backward
  search for the last record now reads over up to about 8 MiB of punched
  zeros where it read a few small chunks. Not measured.
- The base configs other than those in the table were not rerun with
  `KeepLen`.
