# dendro v6 crash replay on ext4 and xfs

Harness: `docs/journal/2026-12-09-crash-replay/` in the dendro repository
(README.md there).

## Question

On ext4 and xfs (default mkfs and mount options, c7i.xlarge), does every
prefix of the block writes a v6 workload issued, cut at a flush or FUA
entry or at a sampled write between them, leave an archive that opens,
verifies, holds every tick whose `sync` had returned before the cut (in
order, with nothing more than one queued tick past the last acknowledged
one), and still does after `ArchiveMut::open` and close?

## Method

dm-log-writes records every write, flush, FUA and discard below the
filesystem, with marks inserted after each acknowledged call. xfstests'
replay-log replays the log to each point; a dm snapshot of the replayed
device is mounted normally (journal replay included) and checked.
Workloads: append with a sync per tick; seals and evictions (Index records
and punches); the rebase while writing (thresholds lowered) and at close;
kill and reopen; in-place conversion of a v5 file written by dendro 0.8.3.

## Prediction

Every point passes on both filesystems: v6 commits by appending a record
and calling fdatasync, and its recovery truncates at the last whole record,
so a prefix of the block log can lose only unacknowledged ticks.

## What refutes it

Any point where an acknowledged tick is missing, a read or verify fails, the
archive does not open, or recovery loses rows a read-only open returned.
A failure that the filesystem checker also flags points at the filesystem
or the replay, not at dendro; it is reported separately.
