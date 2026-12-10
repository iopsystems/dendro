---
status: implemented
opened: 2026-12-10
updated: 2026-12-10
---

# Writing the bytes a failed sync dropped again before the next sync

## Goal

Fix finding 7 of [the deterministic simulation
entry](2026-12-09-deterministic-io-simulation.md): a record or sync marker
that the writer keeps in the log after a failed sync is never written to
disk, so a commit acknowledged after it is lost at the next power loss.

Code citations are `file:line` at main's 72e292a unless stated.

## The problem

On Linux a failed `fsync`/`fdatasync` (`EIO` from writeback) marks the
pages it could not write clean and reports the error once per file
description (the inode's `wb_err` errseq). The page cache keeps the bytes,
so reads still return them. A later sync, on the same description or
another, returns 0 without writing them, unless a later call has dirtied
their 4 KiB block again (a write into it, a truncate or punch that cuts
into it). The simulated filesystem models exactly this
(`Inode::dropped`, `src/archive/v6/sim/fs.rs:316`).

The writer reaches a sync that must make such bytes durable in two ways.

(a) Across a writer's death. Writer A writes commit C; its sync fails; A
is killed before it truncates C. Writer B's open finds C as the last
record and syncs it (FORMAT-v6.md §2.4, "A writer opening a file syncs it
before its first append"), either in `truncate_tail` (called at
`src/archive/v6/writer.rs:1076` when a killed writer left zeros after the
log) or at `src/archive/v6/writer.rs:1097`. B's description sampled the
errseq after A saw the error, so B's sync returns 0 and writes nothing of
C. B then appends and acknowledges commits after C. A power loss leaves C
as whatever the disk held, and B's commits are cut off behind it.
Directed test:
`sim::directed::a_record_whose_sync_failed_survives_the_next_writers_open_and_commit`.

(b) Within one writer. Commit K's sync succeeds and its 64-byte sync
marker M is written without a sync (§2.4). The next commit's sync fails
and drops M's write with the commit's. `append_moving` truncates to the
end of the log (`src/archive/v6/writer.rs:1316`), which keeps M, and the
truncate's sync succeeds on the same description. A shrinking truncate
dirties only the block it cuts into, and the next commit dirties only the
blocks it writes, so a part of M in an earlier block, or all of M when it
ends at a block boundary, stays off the disk. Seeds at 5632347: random
in-order 7546; punch in-order 346, 613, 693, 755 and 1243.

## Candidates

1. Before a sync that must make earlier bytes durable, write the bytes
   written since the last successful sync again (`pwrite` of the same
   bytes at the same offsets), so their pages are dirty and the sync
   either writes them or fails. This applies to the open's sync of a
   killed writer's last record, and to every sync a handle makes after one
   of its own syncs failed. Cost: rewriting at most the bytes since the
   last successful sync.
2. Treat a failed sync as fatal for the handle: every later call fails,
   and the next open recovers. The open cannot see a dead predecessor's
   errseq (the error was reported to A's description and consumed), so
   for (a) the open must rewrite the bytes anyway; option 2 does not
   remove option 1's code from the open path. It only replaces (b)'s
   rewrite with a forced reopen, which turns one transient `EIO` into an
   outage of the handle for every caller (`Writer` and `ArchiveMut` would
   need a reopen path they do not have today).

## Decision

Option 1. It is required for (a) whichever option handles (b), and for
(b) it costs a 64-byte write in the failure path only, where option 2
would make a transient error permanent for the handle.

How it is applied:

- The open rewrites the killed writer's possibly unsynced tail before
  each of its syncs until one succeeds: the last record, and the sync
  markers immediately before it (`log::unsynced_tail`). Those are the only
  bytes a dead writer can have kept in the log without a successful sync,
  because the writer syncs every record except a marker, and writes a
  marker only after the preceding commit's sync returned. The open reads
  these bytes back from the file, since the dead writer's memory is gone;
  they are the bytes the open itself framed. The open cannot tell whether
  a sync failed, so it rewrites on every open. For a closed file the tail
  is `Closed` alone (an `Index` precedes it), well under a block; after a
  writer was killed mid-commit it is that commit, which can be a segment of
  several MiB, read and written in 1 MiB pieces. The rewrite is repeated
  before every sync until one succeeds, not done once: when the open's
  first sync fails (in the truncate of the zeros after the log), the open
  falls back to overwriting those zeros and syncs again, and that failure
  left the tail's pages clean once more. A first version rewrote once;
  the review found this path, and
  `a_record_whose_sync_failed_survives_a_failed_sync_in_the_next_writers_open`
  fails on it.
- Within one handle, the writer keeps in memory a copy of the bytes it
  wrote into the log since its last successful sync: sync markers, and a
  new file's first records written before its first sync (a rebase
  copy's magic and header, a durable conversion copy's header and first
  index). A failed sync sets a flag; while it is set, every sync first
  writes that copy again at its offsets. A successful sync clears both.
  Records other than markers need no copy: a record whose sync failed is
  removed from the log by the cleanup, and a record whose sync succeeded
  is durable.

The in-memory copy is used rather than a read-back because after a failed
writeback the pages are clean, and the kernel may evict clean pages; a
read after eviction returns what the disk holds, and writing that back
would make the loss durable. At open there is no such copy, and the open
already depends on the page cache's bytes to frame the tail.

Two limitations follow:

- The open's read-back is not checked against what the open framed. If
  the kernel evicted the tail's clean pages between the open's framing
  and the read-back, the rewrite writes what the disk holds and the open
  goes on. Checking the bytes would mean decoding the tail's blobs again;
  the window is the open's own few calls (longer only after a failed sync
  in the open), so it is left.
- A rewrite is an overwrite inside the file's length, now made at every
  writer open. Where an overwrite allocates (a copy-on-write filesystem,
  or APFS while a snapshot shares the blocks), a full volume fails it
  with `ENOSPC`, and the open with it. The full-volume fallback of
  §10.1, which overwrites the zeros after the log, already assumes an
  overwrite needs no new block, so this adds no new assumption; I have
  not tested either on such a filesystem. Every writer open already
  changed the file's mtime (`release_stale_preallocation`'s two
  `ftruncate` calls), so this adds nothing there.

## Interaction with other planned changes

A separate change will decide whether a writer's file length may ever
decrease, and may replace the truncate in a failed append's cleanup with a
write of zeros over the failed record. This fix does not depend on the
truncate: the rewrite is done before whatever sync follows the cleanup,
and it touches only bytes before the end of the log, which neither a
truncate to the end nor a zero write past it changes. A zero write would
also dirty the block that holds the end of the log, as the truncate does
now; neither reaches a marker's part in an earlier block, so the rewrite is
still needed.

Rolling buffers are planned to move to a ring-mode file in which a failed
sync abandons the slot. This change fixes the linear file, which
recordings keep using.

## Results

Commits: 62575ca (this entry's decision), 2f8fbb8 (the fix), 61485a9 (a
test for the open's walk over markers), 6df78b8 (the open's rewrite
repeated before every sync until one succeeds, after the review). The
sweeps, directed tests and seed runs below ran on these changes as first
committed on 72e292a, before the branch was rebased onto main; the
rebase brought in only a change to the v5 conversion, which the
simulation does not run, so the seeds give the same schedules at
6df78b8.

**Directed tests** (`src/archive/v6/sim/directed.rs`, run with `cargo test
--release --features test-support --lib sim::directed`):

| Test | Case | On main (72e292a) | On the branch |
| --- | --- | --- | --- |
| `a_record_whose_sync_failed_survives_the_next_writers_open_and_commit` | (a) | fails ("a blob at offset 984 does not match its CRC"); was `#[ignore]` | passes; `#[ignore]` removed |
| `a_synced_record_survives_the_next_writers_open_and_commit` | control of (a) | passes | passes |
| `a_marker_across_a_block_boundary_survives_a_failed_sync_after_it` | (b), marker at block offset 4080 | fails (`verify`: "the bytes from offset 4080 to 4144 ... are not a record and not punched") | passes |
| `a_marker_ending_at_a_block_boundary_survives_a_failed_sync_after_it` | (b), marker at block offset 4032 | fails (`verify`, offset 4032 to 4096) | passes |
| `a_marker_survives_a_successful_sync_after_it` | control of (b) | passes | passes |
| `a_marker_before_a_record_whose_sync_failed_survives_the_next_writers_open` | (a), the marker before `C` crossing a block boundary | not run on main | passes |
| `a_record_whose_sync_failed_survives_a_failed_sync_in_the_next_writers_open` | (a), and the open's first sync fails too | not run on main | passes; fails at 61485a9 (found by the review) |

In both case (b) tests on main, `Archive::open` succeeded and the live
rows were the acknowledged ones; `verify` found the marker's bytes. A
power loss that drops a marker loses the commits after it only when the
open cannot get past it (finding 1's mechanism), which these two images
did not reach.

**Mutations**, each applied by hand to the branch and reverted:

| Mutation | Fails |
| --- | --- |
| `sync_log` never writes `since_sync` again | both case (b) tests |
| the open does not rewrite its tail | `a_record_whose_sync_failed_survives_the_next_writers_open_and_commit` |
| `log::unsynced_tail` takes the last record only, no markers | `a_marker_before_a_record_whose_sync_failed_survives_the_next_writers_open` |

**Sweeps.** In-order images, `strict` on, one run per seed, on a 16-core
Mac shared with other jobs (load average 30 to 150 during the runs): the
punch profile seeds 0..5000 and the random profile seeds 0..10000, in
each of the three modes, on main at 72e292a and on the branch at 6df78b8.
Main's punch counts equal the simulation entry's long-run table at
5632347 (180, 130 and 130 failures; finding 7 at 5, 6 and 6), and so do
its random counts (56, 48, 48; finding 7 at 1 each).

Finding 7's two classes are a dead writer's file that does not open
("the record at offset N ... does not check" after a crash) and `verify`
after the final close finding bytes that are not a record:

| Run | Finding 7 on main | Finding 7 on the branch | All failures, main | All failures, branch |
| --- | --- | --- | --- | --- |
| punch, adversarial | 5 (346, 755, 1243, 1381; `verify` 613) | 0 | 180 | 160 |
| punch, ext4 | 6 (693 added) | 0 | 130 | 110 |
| punch, xfs | 6 | 0 | 130 | 110 |
| random, adversarial | 1 (7546) | 0 | 56 | 54 |
| random, ext4 | 1 | 0 | 48 | 46 |
| random, xfs | 1 | 0 | 48 | 46 |

The other classes, by first violation (main → branch):

| Class (message of the first violation) | punch adv. | punch ext4, xfs | random adv. | random ext4, xfs |
| --- | --- | --- | --- | --- |
| synced read `Corrupt`, "the record at offset N ... does not check" (finding 4) | 77 → 65 | 78 → 65 | 29 → 32 | 33 → 31 |
| open `Corrupt`, same message (finding 6's) | 35 → 30 | 34 → 30 | 2 → 4 | 2 → 4 |
| plain read `Corrupt`, same message (not traced) | 4 → 11 | 4 → 11 | 0 → 0 | 0 → 0 |
| `Corrupt`, "a second index" (finding 3), open, synced and plain reads | 8 → 4 | 8 → 4 | 11 → 10 | 11 → 10 |
| open finds no file (finding 5), either message | 51 → 50 | 0 → 0 | 12 → 7 | 0 → 0 |
| synced read, "the newest index, or a record between it ... does not check" | 0 → 0 | 0 → 0 | 1 → 1 | 1 → 1 |

Each seed's schedule depends on the number of simulated calls, and the
fix adds a write at every writer open and before the first sync after a
failed one, so the same seed runs a different schedule on the branch.
A class's count moves for that reason alone. The three classes with the
message "does not check" sum to 116 on main and 106 on the branch in
each punch mode, 31 and 36 in random adversarial, and 35 and 35 in random
ext4 and xfs. The plain-read class rose from 4 to 11 in each punch mode. To tell a rise
caused by the change from one caused by the shifted schedules, the punch
profile in adversarial mode was run again on seeds 5000..10000, on both
sides:

| Class | main | branch |
| --- | --- | --- |
| all failures | 189 | 163 |
| finding 7 (a dead writer's file does not open, "does not check") | 5 (5131, 6232, 7174, 9092, 9172) | 0 |
| synced read `Corrupt`, "does not check" | 91 | 76 |
| open `Corrupt`, "does not check" | 34 | 35 |
| plain read `Corrupt`, "does not check" | 6 | 5 |
| finding 5 (no file), either message | 49 | 39 |
| finding 3 ("a second index") | 4 | 7 |
| a recovered state that does not descend from an acknowledged one | 0 | 1 (9793) |

The plain-read class did not rise there (6 and 5), so I take the rise on
0..5000 as the schedule shift.

Measured: finding 7's classes are at 0 on the branch in every sweep
above (on main: 5, 6, 6, 1, 1, 1 and 5). Inferred: the moves in the
other classes, in both directions and by up to 15 seeds of 5000, are the
schedule shift and not the change. Each was compared once per side, with
no repeat of a seed range under a second shift, so a small real effect
on those classes cannot be ruled out from these counts.

One branch seed traced, punch adversarial 0 (plain read, record at
2304): the record is a segment that an eviction made dead and a punch cut
into (the punch at [4096, 4210688)); a reader held a view naming it. No
rewrite of this change is in that part of the trace; I did not trace it
to a line.

**A lost acknowledged state, not caused by this change.** Branch seed
9793 (punch, adversarial, in-order) fails invariant 2: the file a dead
writer left holds state 32 (a tick of row 7) and not the acknowledged
state 33. The trace: the tick's commit is written, its sync fails, and
the truncate after it fails with `EIO` at `set_len`, so the record stays
in the file and `torn_tail` stays set. The next operation, an eviction
with nothing to evict, is acknowledged without a write:
`ArchiveMut::commit_ops` (`src/archive/store/mutate.rs:249`) returns `Ok`
for an empty operation list without reaching the writer, so it does not
retry the truncate. The writer's reopen then fails at `set_len` too, and
the writer is gone. Any open of the file finds the failed tick as the
last record. §2.4 allows a failed commit to become durable when its
writer is killed before the retried truncate succeeds; it does not
consider a later acknowledgement with no append in between. No rewrite of
this change runs in that window (the cleanup fails before its sync), and
main at 72e292a passes 9793 only because its schedule differs. A fix
would make an empty commit retry a pending truncate, or fail; it is left
for a separate change.

**A panic, not caused by this change.** At 61485a9, punch in-order
adversarial seed 1182 failed invariant 6: a reader task panicked at
`unreachable!("chain[0] is an index record")` in `build`
(`src/archive/v6/log.rs`). The trace: the writer appended an `Index` at
12972936, its sync failed, the writer truncated it away and then wrote
the eviction commit's sync marker at the same offset, with the same
record number the failed `Index` had. A reader that had framed the
`Index` during its walk framed the marker in `build`, saw the number
match, and took the record for the index. Main at 72e292a passes seed
1182 and so does 6df78b8, because their schedules differ; the race is in
main's code (a failed append's number is reused at the same offset by a
record of another kind) and this change does not touch it. It did not
appear in the sweeps above. It is recorded here for a separate fix:
`build` should check the kind as well as the number.