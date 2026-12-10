---
status: open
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
  rebase copy's magic and header, which are written before its first
  sync. A failed sync sets a flag; while it is set, every sync first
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
  or APFS while a snapshot shares the blocks), a full volume fails it with
  `ENOSPC`, and the open with it. The full-volume fallback of §10.1, which
  overwrites the zeros after the log, already assumes an overwrite needs
  no new block, so this adds no new assumption; I have not tested either
  on such a filesystem. Every writer open of a closed file now also
  updates its mtime.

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

To be filled in when the fix lands.
