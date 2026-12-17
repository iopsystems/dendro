---
status: open
opened: 2026-12-16
updated: 2026-12-16
---

# Segments or the rebase: a directory of segment files, segments inside one file, or today's single file

Draft. This commit holds only the NO-GOs, written before any of this
entry's numbers were computed. The rest of the entry follows in later
commits.

## The options

- **A, a directory of segment files.** The archive is a directory. The
  log is a sequence of files of at most S bytes, each immutable once
  closed. A file whose records are all dead is unlinked. A file that
  still holds live records is freed by copying them forward first.
- **B, fixed segments inside one file.** The archive stays one file,
  divided into regions of S bytes. A region whose records are all dead is
  reused whole. A region that still holds live records is freed by
  copying them forward first.
- **C, today's single file** (FORMAT-v6 §10): dead records punched, live
  rows carried (§10.4), and a rebase that copies the live content to a
  new file and renames it (§10.6).

S is 16, 64 and 256 MiB.

## NO-GO, written before the numbers

Each threshold compares an option with C in the same replay, so it does
not depend on how this machine's filesystem allocates. "Allocated" is the
mean over the measured half of the run, as in the earlier hindsight
entries. Where an option has a cleaning target, the threshold applies to
the best of the three segment sizes at the target this entry proposes, not
to a target tuned after the fact.

**A is NO-GO** if any of these holds:

1. At 15-minute or 4-hour retention, its allocated mean is more than
   1.25 times C's.
2. At either retention, the bytes it writes per hour, copies included, are
   more than 1.5 times C's.
3. For the 24-hour linear recording, it cannot keep a loss bound of
   seconds without shipping the open segment in ranges the way C's
   uploader does, and its bytes uploaded are not below C's. (Then it buys
   nothing for S3.)

**B is NO-GO** if 1 or 2 above holds for it, or if, for the 24-hour linear
recording, its file's size is more than 2 times its live bytes. Keeping a
linear recording's apparent size near its live size without a rebase is
the reason to have B at all; if reuse cannot do that, B is C with a
harder reader.

**C stays the baseline unless** one of these holds:

1. At 4-hour retention its allocated mean is more than 1.25 times v5's
   in the same replay (188.3 MB in the
   [time-ordered copy entry](2026-12-14-time-ordered-copy.md)).
2. For the 24-hour linear recording, its bytes uploaded (the chunks plus
   the dense copy at close) are more than 20 times the dense copy's
   bytes.

**The cleaning rule A and B are measured with**, fixed before the numbers
(second commit of this entry, before the model ran):

- A segment (a file in A, a region in B) with no live record is freed at
  once, at no cost.
- While the segments in use total more than F times the live bytes, the
  writer cleans one closed segment: the one with the fewest live bytes,
  the oldest on a tie. It copies the segment's live content forward and
  then frees it. It does not clean a segment more than half live; if no
  closed segment qualifies, it waits.
- Live content copied forward is written apart from new appends: segment
  blobs into "cold" segments of their own, in `last_ts` order, and rows
  as `CarryRows` into the head. So a blob that never dies is copied at
  most once, and blobs copied together die together.
- F is 1.5, the carry's factor (FORMAT-v6 §10.4). F of 1.25 and 2, and no
  copying at all (a segment is freed only when wholly dead, the ring's
  rule), are reported beside it as sensitivity, not used for the verdict.

None of these decides the one-file requirement. A breaks it by
construction. Whether that is acceptable is the owner's question, and
this entry only states what A does to it.
