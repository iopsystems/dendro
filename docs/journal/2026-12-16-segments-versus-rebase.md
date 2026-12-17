---
status: open
opened: 2026-12-16
updated: 2026-12-17
---

# Segments or the rebase: a directory of segment files, segments inside one file, or today's single file

## Question

v6 is one append-only file (FORMAT-v6 §2). Dead records are punched
(§10.3). Live rows are carried forward (§10.4). A rolling buffer's apparent
size grows until a rebase copies the live content to a new file and
renames it (§10.6). That works: on SystemsLab, main allocates 0.80 times
v5 at a 4-hour lookback ([hindsight on v5 and
v6](2026-12-11-hindsight-v5-v6.md)). But it costs:

- the rebase's copy, its deadline checks and its sync;
- a linear recording whose apparent size runs far ahead of its live size
  (about 12 times live after 4 hours on Gate 2's I2 run, [container
  entry](2026-11-18-single-file-log-container.md));
- an S3 uploader that needs a punch floor, so the writer does not punch
  bytes the uploader has not shipped ([shipping a recording in
  chunks](2026-12-15-shipping-a-recording-in-chunks.md), requirement W1,
  the punch floor, and W2, an API that returns a range of the file safe
  to ship).

The owner prefers segments to the rebase and asked for this comparison
before v6 is frozen for 0.9.0. This entry compares three options. It
builds none of them and changes nothing in `src/`. It does not decide
whether the "one file in every state" requirement (container entry,
"Goal") still holds. That is the owner's question; this entry says what
each option does to it.

## The options, as format sketches

**C, today's single file** (FORMAT-v6 as merged). One file of records.
Dead records are punched once an `Index` after them is durable. Live
rows in mostly dead tick records are restated by `CarryRows`. Apparent
size is bounded by a rebase while writing, which copies the live content
into `<path>.dendro-rebase` in `last_ts` order in 4 MiB commits, syncs
it, and renames it over the archive, while live bytes are at most
256 MiB.

**A, a directory of segment files.** The archive path names a
directory. The log is a sequence of files `<n>.log`, each holding
FORMAT-v6 records (§2.2 framing unchanged), at most S bytes, immutable
once closed. A sketch of what changes:

- A `ref` (§2.1) and every record offset in an `Index` (`LiveRecords`,
  `CallerRuns`, `rows_from`, `Streams.carry`) gain a file number.
  `index_offset` in the head is per file, plus the file number of the
  newest index.
- Open lists the directory, takes the highest-numbered file, and runs
  §4.2 inside it. An index there may name records in older files.
- Nothing is punched. A closed file whose records are all dead is
  unlinked. A closed file that is mostly dead is cleaned: its live rows
  are restated as `CarryRows` in the head file, its live segment blobs
  are copied, in `last_ts` order, into "cold" files of their own, a commit
  recording where they went is made durable, and then the file is
  unlinked and the directory synced. Copied blobs go apart from new
  appends so that a blob that never dies is copied once, and blobs
  copied together die together.
- No rebase. The temporary file, the rename, `Superseded` and
  `generation` (§10.6, §12.1) are not needed while writing.
- A finished recording becomes one artifact by an export at close: the
  dense single-file v6 form `snapshot_into` already writes (§11.2), then
  removal of the directory. Above some size the export does not fit in a
  close's time, as C's rebase at close does not (`REBASE_AT_CLOSE_MAX_LIVE`,
  256 MiB), and the finished recording stays a directory.
- Prior art, checked on 2026-12-16: Prometheus's WAL is numbered segment
  files "limited to 128MB by default", written in 32 KB pages, with
  records "never split across segment boundaries"
  ([wal.md](https://github.com/prometheus/prometheus/blob/main/tsdb/docs/format/wal.md)).
  Truncation writes a checkpoint, "a filtered WAL" keeping the series
  still in the head, into `checkpoint.X`, then deletes "the first 2/3rd
  of the segments"; replay starts from "the checkpoint with the biggest
  number" because "creation of a checkpoint and deletion of WAL segments
  are not atomic" ([Ganesh Vernekar, Prometheus TSDB WAL and
  checkpoint](https://ganeshvernekar.com/blog/prometheus-tsdb-wal-and-checkpoint/),
  2020). A checkpoint is the copy-forward this entry calls cleaning.
  Thanos's sidecar "uploads TSDB blocks to an object storage bucket as
  Prometheus produces them every 2 hours", and "if it crashes and
  restarts you will lose ~2 hours of metrics"
  ([sidecar](https://thanos.io/tip/components/sidecar.md/)): shipping
  only closed, immutable units bounds loss by the unit's span.

**B, fixed regions inside one file.** The archive stays one file,
divided into regions of S bytes. Each region starts with a header (a
sequence number and the previous region's end). Records are appended to
the head region. A region with no live record is reused for the next
head region, the lowest-numbered free region first. A mostly dead region
is cleaned as in A, into cold regions. This is close to a ring-mode
design drafted for hindsight buffers on 2026-12-11 (reviewed three times,
not merged), plus cleaning. That draft divides the file
into fixed slots, each opened by a slot header with a sequence number,
and reuses the oldest slot once it is dead. It keeps live rows where they
are: a slot holding a live row is not reused, and when its size cap
forces reuse, the writer first seals every stream with a live row in it.
That is the "no copying" row below.

Does B help a linear recording, since a file's front cannot be cut? Only
through reuse. Regions at the front are not cut, they are written again
once cleaned, so the file stops growing at the regions in use. Without
reuse, B is C without punching. The price of reuse is that bytes at an
offset change: no reader may assume that bytes before the end are either
the same or zeros, which §2.4's synced test, §12.1's refresh and the S3
uploader all assume today. The ring draft found this too: §2.4's test
takes a commit as synced when the 4 bytes after it are not zero, and in a
reused region those bytes belong to an earlier pass, so the draft checks
the next record against the region's sequence number instead.

## NO-GO, written before the numbers

The NO-GOs and the cleaning rule below are as committed before the
results. The pull request that adds this entry (#148) carries them as
commits of their own, ahead of the commits with the model and the results. The
NO-GOs' commit came before I had read any output of this entry's runs.
The cleaning rule's commit came after I had read C's 15-minute figures,
and before the commit that adds the model. That is commit order, not
elapsed time: git shows which came first, not how long the model had
been in hand. The model's `Index` size (`INDEX_BASE` and `INDEX_PER_SEG`
in `segmodel.rs`) is fitted to C's measured `Index` sizes at 15 minutes
and at 4 hours, so C's 4-hour run had been read before the model was
written, and A's and B's figures depend on C's run in that one respect.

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
(its own commit, ahead of the commit that adds the model):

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

## Method

Byte counts only. No timing in this entry was measured.

**The workload** is the hindsight replay of
[2026-12-14-hindsight-carry](2026-12-14-hindsight-carry.md): 112 streams
shaped from the 4-hour v5 recording of Gate 2's I4 (SHA-256
`d7b8eb2331f70d922f20cbb67619bb39d8433fc210056f67e1e0ecbd7f71c299`), a
tick commit of about 108,000 bytes a second, staggered seals every 300
ticks, and two retention passes per tick. Three runs:

- 15-minute buffer: 1,800 ticks, retention 900, means over the last 900
  ticks;
- 4-hour buffer: 57,600 ticks, retention 14,400, means over the last
  28,800 ticks (8 hours of row time, two or more rebase cycles in C);
- 24-hour linear recording: 86,400 ticks, nothing evicted, figures over
  the whole run and at its end.

**C is measured** with the real library: main at faff172 with the
hindsight-carry entry's `measure.patch` applied for the build and
reverted, through its `replay_carry` probe, on a Mac (APFS, 4,096-byte
blocks). Allocated bytes on APFS vary by about 2 MB between identical
runs at 15 minutes (that entry, four runs each). One run per
configuration here. A second build added
[`no-carry.patch`](2026-12-16-segments-versus-rebase/no-carry.patch),
which raises §10.4's floor out of reach, to see what the carry costs; it
ran all three workloads. Every C figure below is in
[`c-results.txt`](2026-12-16-segments-versus-rebase/c-results.txt): each
run's `end:` line, `analyze.sh`'s summary of each rolling buffer's
measured half, and the bytes appended by record kind and tag.

**A and B are modelled**, since neither exists:
[`segmodel`](2026-12-16-segments-versus-rebase/probe/src/bin/segmodel.rs)
derives the same workload from the same recording as `replay_carry`
does, and appends the records a v6 writer appends for it: a tick commit,
a seal commit, a drop commit when retention drops segments, a 64-byte
sync marker after each, and an `Index` every 16 MiB (§4.3's cadence;
A and B need no `Index` to punch, so they have no post-retention
`Index`). Record sizes follow §2.2's framing and §3.2's operations. The
`Index` size is fitted to C's measured indexes (745,814 bytes mean at 15
minutes, 1,066,760 at 4 hours): 721,500 bytes plus 64 per live segment.
Records go into segments of S bytes. A record is live while it holds an
unsealed row or an unexpired segment blob, until an `Index` follows it,
and while it is the newest `Index`. Cleaning follows the committed rule
(above).

**How well the model matches C** on what does not depend on layout, at
15 minutes: mean live rows 16,774,172 bytes in both; mean live segment
blobs 8,858,730 bytes in both; tick, seal and drop commits with markers
432.33 MB an hour in the model against 432.38 in the library. At 24
hours the model's commits are 432.1 MB an hour against the library's
438.6 (1.5% low); I did not trace the difference.

What the model leaves out, each in A's and B's favour: the zeros a live
writer keeps after its log (§10.1, up to 8 MiB, which C's allocated
bytes include); the filesystem's own allocation; and preallocation of a
region in B (the model counts the head region as far as it is written).
At 4 hours 8 MiB is 5% of C's allocated mean.

A's allocated bytes are the bytes of its files in use, which is also its
apparent size: nothing is punched. B's file size is its regions up to
the highest in use, each counted whole except the head, which is also
its allocated size.

## Results

Sizes in MB (10^6 bytes), means over the measured span with the maximum
in brackets. Appended is MB per hour of row time. "Copies" is the
commits cleaning writes: carried rows and copied blobs in A and B, the
carry's commits and the rebase's copy commits in C. The `Index` column
counts every `Index`, including those written inside a carry's commit or
a rebase in C, and those a cleaning wrote in A and B. Every A and B figure is at F = 1.5 unless the
row says otherwise. Raw output: C's in
[`c-results.txt`](2026-12-16-segments-versus-rebase/c-results.txt), A's
and B's in [`model-results.txt`](2026-12-16-segments-versus-rebase/model-results.txt)
and [`posthoc.txt`](2026-12-16-segments-versus-rebase/posthoc.txt).

### 15-minute buffer

| option | allocated | apparent | live | files or regions | appended | of which copies | `Index` |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| C (measured) | 44.5 [59.0] | 306.5 | 32.7 | 1 | 866.2 | 272.9 | 161.0 |
| C, carry off (measured) | 52.4 [66.3] | 195.2 | 40.3 | 1 | 584.2 | 0 | 151.9 |
| A, 16 MiB | 50.5 [63.6] | 50.5 | 41.1 | 4.1 [5] | 487.8 | 34.7 | 20.8 |
| A, 64 MiB | 55.6 [81.4] | 55.6 | 43.3 | 2.1 [3] | 617.9 | 161.8 | 23.8 |
| A, 256 MiB | 171.9 [224.5] | 171.9 | 40.3 | 1 | 450.2 | 0 | 17.8 |
| B, 16 MiB | 75.4 [79.3] | 75.4 | 41.1 | | 487.8 | 34.7 | 20.8 |
| B, 64 MiB | 143.5 [145.5] | 143.5 | 43.3 | | 617.9 | 161.8 | 23.8 |
| B, 256 MiB | 171.9 [224.5] | 171.9 | 40.3 | | 450.2 | 0 | 17.8 |
| A, 16 MiB, no copying | 141.8 [166.7] | 141.8 | 40.3 | 9.0 [10] | 450.2 | 0 | 17.8 |

A 256 MiB segment holds about 36 minutes of this buffer's appends, more
than the whole 30-minute run, so in this run it is never closed and
nothing is freed; a longer run would close it, but the footprint would
still be at least one such segment, several times the buffer's live
bytes. The 64 MiB rows are also from a run only about seven fills long.

### 4-hour buffer

| option | allocated | apparent | live | files or regions | appended | of which copies | `Index` |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| C (measured) | 170.1 [182.0] | 1,332.9 | 153.9 | 1 (6 rebases) | 970.7 | 328.8 | 209.6 |
| C, carry off (measured) | 186.4 [196.5] | 1,367.2 | 168.3 | 1 (3 rebases) | 643.7 | 34.5 | 177.0 |
| A, 16 MiB | 243.2 [251.5] | 243.2 | 167.8 | 15.9 [17] | 494.6 | 33.0 | 29.3 |
| A, 64 MiB | 239.0 [279.1] | 239.0 | 165.4 | 4.6 [6] | 628.9 | 159.9 | 36.8 |
| A, 256 MiB | 330.9 [506.1] | 330.9 | 168.0 | 2.0 [2] | 558.9 | 96.9 | 29.7 |
| B, 16 MiB | 282.7 [285.2] | 282.7 | 167.8 | | 494.6 | 33.0 | 29.3 |
| B, 64 MiB | 367.9 [402.7] | 367.9 | 165.4 | | 628.9 | 159.9 | 36.8 |
| B, 256 MiB | 872.6 [1,059.6] | 872.6 | 168.0 | | 558.9 | 96.9 | 29.7 |
| A, 16 MiB, no copying | 1,813.8 [1,841.0] | 1,813.8 | 166.3 | 109.2 [111] | 459.6 | 0 | 27.3 |

C's copies are 277.1 MB an hour of carry commits and 51.7 of the
rebase's copy commits (six rebases, about 138 MB each, as in the
time-ordered copy entry). The carry-off rows are a build with
`no-carry.patch`, and are here because Recommendation 2 turns on them.
They match the hindsight-carry entry's "before" build in bytes appended
(643.7 MB an hour here, 645 there) and, at 15 minutes, in allocated bytes
(52.4 MB here, 53.0 there). At 4 hours they do not: 186.4 MB here against
260.9 there, because the time-ordered copy landed on main after that
entry's runs, and this build has it.

### Cleaning target, sensitivity

Not used for any verdict. F = 1.25 and 2 were fixed as sensitivity
in a commit ahead of the model's; F = 1.1 and 4 MiB segments were added after the
numbers above were seen. Every run in `posthoc.txt` is listed.

| run | A allocated | B file | appended | of which copies |
| --- | ---: | ---: | ---: | ---: |
| 15 min, 16 MiB, F 1.25 | 44.3 | 59.2 | 497.2 | 44.0 |
| 15 min, 16 MiB, F 2 | 67.7 | 98.4 | 485.4 | 32.3 |
| 15 min, 16 MiB, F 1.1 (after) | 44.5 | 59.2 | 516.9 | 60.7 |
| 15 min, 4 MiB, F 1.1 (after) | 42.9 | 51.7 | 488.0 | 34.8 |
| 15 min, 4 MiB, F 1.25 (after) | 48.5 | 58.4 | 486.4 | 33.3 |
| 4 h, 16 MiB, F 1.25 | 201.2 | 231.9 | 494.8 | 33.2 |
| 4 h, 16 MiB, F 2 | 325.2 | 367.6 | 492.4 | 30.9 |
| 4 h, 16 MiB, F 1.1 (after) | 227.7 | 263.2 | 530.2 | 66.7 |
| 4 h, 4 MiB, F 1.1 (after) | 192.0 | 215.0 | 505.2 | 42.8 |
| 4 h, 4 MiB, F 1.25 (after) | 207.0 | 226.2 | 494.6 | 32.9 |

A cannot go below its own live bytes, and those are larger than C's: at
4 hours 167 MB against 154. Without punching, a tick record that holds
one unsealed row stays whole, and without C's carry it stays until its
segment is cleaned. So even at F = 1.1 with 4 MiB files, A is 1.13 times
C at 4 hours. At 16 MiB, lowering F from 1.5 to 1.25 costs almost no
extra copying (33.0 to 33.2 MB an hour): almost all a closed file holds
live is blobs, each copied once to a cold file. Lowering it further is
not monotonic: at 16 MiB, F = 1.1 gives 227.7 MB and twice the copying,
because the cleaner then takes files young enough to hold live rows.

The model holds A near F times its live bytes (243.2 against 1.5 x 167.8
= 251.7 at 16 MiB). So A's 4-hour verdict is a statement about F = 1.5:
at that target A passes 1.25 times C only if its live bytes are under
about 142 MB, and they are 167.

### 24-hour linear recording

| option | at the end: allocated | apparent | live | appended over 24 h | of which copies | `Index` | rebases or cleanings |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| C (measured) | 868.7 | 17,750.3 | 801.9 | 21,434.8 | 6,756 | 4,152 | 2 rebases |
| C, carry off (measured) | 893.5 | 12,884.9 | 816.4 | 13,038.2 | 0 | 2,512.3 | 0 |
| A, 16 MiB | 1,212.7 | 1,212.7 | 815.1 | 12,228 | 718 | 1,142 | 615 |
| A, 64 MiB | 1,161.3 | 1,161.3 | 815.0 | 12,410 | 888 | 1,152 | 168 |
| A, 256 MiB | 1,118.3 | 1,118.3 | 815.0 | 12,655 | 1,150 | 1,135 | 43 |
| B, 16 MiB | 1,253.4 | 1,253.4 | 815.1 | 12,228 | 718 | 1,142 | 615 |
| B, 64 MiB | 1,286.7 | 1,286.7 | 815.0 | 12,410 | 888 | 1,152 | 168 |
| B, 256 MiB | 1,297.8 | 1,297.8 | 815.0 | 12,655 | 1,150 | 1,135 | 43 |

C's carry commits are 273 MB an hour in a linear recording, as in the
rolling buffers (273 and 277): the staggered seals are the same. With
the `Index` records written inside carries (101 MB an hour here, more
than in the buffers), the carry costs 374 MB an hour. In a linear recording that
buys little. Turning the carry off raised the final allocated size by
24.8 MB (2.9%) and cut the bytes appended by 39%. It also removed both
rebases: with the carry, apparent size passed 16 times live early, while
live bytes were still under 256 MiB.

## Bytes rewritten, and the bound per row

| | C | A and B (model) |
| --- | --- | --- |
| rows, bytes rewritten per row byte | carry commits over rows born (388.65 MB an hour): 0.70 (15 min), 0.71 (4 h), 0.70 (24 h), framing and per-row fields included, so an upper bound on row payload | row payload carried over row payload born: 0.002 (15 min, 16 MiB) to 0.33 (15 min, 64 MiB) |
| rows, rewrites of one row, observed | not traced | at most 1 |
| segment blobs, bytes rewritten per blob byte | 1.6 at 4 h (51.7 MB an hour of the rebase's copy commits for about 32.4 born) | 0.9 to 1.9 |
| segment blobs, rewrites of one blob, observed | not traced; at most one per rebase | at most 2 |
| bound on a row that never seals | none: every carry of its stream restates it (§10.4) | none: once each time its file is cleaned |

The bound for a row that never seals is the same in all three: one
rewrite per pass of the cleaner or the carry over it, for as long as it
lives. A and B rewrite rows only when a whole file is cleaned, about
once per pass through the files in use; C's carry runs whenever the
records holding only rows pass 1.5 times what carrying would write. The
cost no option escapes is there, but A and B pay it in blobs (each copied
about once) where C pays it mostly in rows (about 0.7 of a row's bytes
carried, at most). How to cap a row's rewrites is a separate question; nothing here
caps it.

## The verdicts against the NO-GOs

**A: NO-GO at the committed F = 1.5**, by criterion 1 at 4 hours, and
it could not have passed there. The cleaner holds A near F times its live
bytes (243.2 MB against 1.5 x 167.8 at 16 MiB), and A's live bytes are
above C's, 167 MB against 154, because without punching a tick record
that holds one unsealed row stays whole. At F = 1.5, A passes 1.25 times
C only with live bytes below about 142 MB. Its best allocated mean is
239.0 MB (64 MiB). At 15 minutes it passes (50.5 MB at 16 MiB, against
C's 44.5). Criterion 2 passes everywhere: A appends 0.51 to 0.65 times
C's bytes at 4 hours, and 0.52 to 0.71 at 15 minutes. Criterion 3 does
not trip: A cannot hold a loss bound of seconds without shipping its open
file in ranges (below), but its bytes uploaded are below C's.

**With F = 1.25 at 16 MiB, A passes every NO-GO.** That setting was
committed before the numbers as a sensitivity run. At 4 hours A allocates
201.2 MB, 1.18 times C's 170.1; at 15 minutes 44.3 MB, 1.00 times C's
44.5; it appends 494.8 MB an hour at 4 hours, 0.51 times C's 970.7, and
497.2 at 15 minutes, 0.57 times C's 866.2; over 24 hours it appends
511.4 MB an hour (`model-results.txt`), about 12.3 GB, or 13.1 GB with
the export at close, below C's 22.2 GB uploaded.

**B: NO-GO**, by criterion 1 at both retentions: 75.4 MB at 15 minutes
(1.69 times C) and 282.7 MB at 4 hours (1.66 times), at its best size,
16 MiB. Unlike A, no setting tried rescues it: at F = 1.25 it is 1.33
times C at 15 minutes and 1.36 at 4 hours, and its best run of all,
4 MiB regions at F = 1.1 (chosen after the numbers), is 215.0 MB at
4 hours, 1.26 times. B is larger than A at every size because a freed region below the
highest one in use stays allocated: the file cannot shrink from the
middle. It passes its linear criterion: its file ends at 1.54 to 1.59
times its live bytes, against C's apparent 22 times.

**C fails its upload gate (condition 2) as measured.** For the 24-hour
recording, C uploads 22.2 GB (the chunks, 21.4 GB, plus a dense copy at
close, estimated as the live bytes, 0.80 GB; no `snapshot_into` was run),
27.7 times the dense copy, against the threshold of 20. The committed text
says C stays the baseline unless this holds; it holds. C passes the 4-hour
gate (condition 1) either way: with the carry, 170.1 MB is 0.90 times v5's
188.3 MB.

**With the carry off, C passes both conditions:** it uploads about
13.9 GB, 17.0 times the dense copy, and allocates 186.4 MB at 4 hours,
0.99 times v5. That setting was not committed beforehand: the carry-off
build was added as a diagnosis of the 24-hour result.

So A and C stand alike. Each fails its committed rule as measured, and
each passes every one of its conditions with one setting changed, a
writer policy and not a format change: the cleaning target for A, the
carry for C. A's setting was fixed before the numbers; C's was not. B
fails at every setting tried. Allocated bytes do not separate A from C:
with A at F = 1.25 and C with the carry on, A is 1.18 times C at 4 hours
and equal at 15 minutes; against C with the carry off, A at F = 1.25 is
1.08 times at 4 hours (201.2 against 186.4). What separates them is in
"What each option does to 0.9.0's date" and in the one-file requirement.

## S3: the 24-hour linear recording uploaded

Every option ships at a period N of 5 s where it ships ranges, as the
shipping entry proposes. "Loss" is what a dead host loses.

| option | bytes uploaded | PUTs | loss | writer and reader work it needs |
| --- | ---: | ---: | --- | --- |
| C, carry on | 22.2 GB (27.7 times the dense copy) | 17,280, plus the close upload | N plus one PUT plus one record held back | W1 (punch floor), W2 (shippable range), dense copy at close; each rebase starts a new prefix (2 here) |
| C, carry off | 13.9 GB (17.0 times) | 17,280, plus the close upload | the same | the same, without rebases here |
| A, closed files only, 16 MiB | 13.0 GB (16.0 times) | 735 (692 head files, 43 cold) | up to one head file: 126 s | an unlink floor: the cleaner must not unlink a file, nor the uploader delete its object, before the relocation that replaces it has shipped |
| A, closed files only, 64 MiB | 13.2 GB | 185 | 497 s | the same |
| A, closed files only, 256 MiB | 13.5 GB | 46 | 1,949 s (32 min) | the same |
| A, head in ranges, 16 MiB | 13.0 GB | about 17,320 (17,280 plus 43 cold files) | as C | W2 for the head file; no W1, since A punches nothing |
| B | as A, per region | as A | as A | as A, and objects keyed by region sequence, not offset: a region's offsets are reused, so the bucket is not a copy of the file |

Bytes uploaded for A and B are the bytes appended (head and cold files)
plus a dense export at close (0.82 GB), so that every option ends with
one finished object. A could instead leave its directory in the bucket
(1.1 to 1.2 GB at the end). A's loss for closed files only is S divided
by the head's append rate, 480 to 496 MB an hour here.

What each needs instead of the shipping entry's W1 and W2:

- **C** needs both: W1 because the writer punches records the uploader may
  not have read, and W2 to find a shippable range safely.
- **A** needs no punch floor and no range API for closed files: they
  never change, so the uploader PUTs a file once it is closed and synced,
  as Thanos does with blocks. It needs a floor of another kind: the
  cleaner may unlink a closed file before the uploader has shipped it, or
  before the cold file and relocation commit that replace its live
  records have shipped, and the newest `Index` in the bucket may still name
  records in it. So the writer unlinks only files, and the uploader deletes
  only objects, below what has shipped: W1 applied to unlinks instead of
  punches. For a loss of seconds it also needs W2 for the head file, which
  is never punched. The bucket mirrors the directory:
  unlinked files are deleted, so it holds about the local size, 1.2 GB at
  the end, where C's bucket holds every byte appended until the close.
- **B** needs what A needs, and a bucket layout of its own, since an
  offset in the file names different bytes over time.

## What each option does to the rest of v6

| | C | A | B |
| --- | --- | --- | --- |
| one file in every state | kept; one exception today: a writer killed during a rebase leaves `<path>.dendro-rebase` beside the archive until the next rebase (§10.6 step 1) or the next writer's open (§8.1) removes it | broken while open and after a crash: the archive is a directory; restored for a finished recording only by an export at close, and not above the export's size limit | kept |
| rezolus's live readers | as built | the ring draft ruled out one file per slot because rezolus's viewer, MCP tools and `recording metadata` open the hindsight buffer as one ordinary archive, live (rezolus `src/hindsight/buffer.rs`, header comment); A brings that back for every live archive | as built |
| `Archive::open` | as built | lists the directory, opens every file the newest index names (an open descriptor per file: 16 mean, 17 most at 4 hours with 16 MiB), and treats a file unlinked under it as §12.3's evicted case | finds the newest region by reading every region header and taking the highest sequence number, as the ring draft's open does, and starts again when a region is reused during the open |
| `refresh` | as built (§12.1), follows rebases by `Superseded` and `generation` | follows the head into the next file; no rebase to follow | must notice that bytes it read were overwritten by a reuse; the ring draft's refresh rereads its own region's header, and on every refresh the headers of the regions the writer can move to next |
| `open_bytes`, the browser reader | as built | needs the single-file export; a directory is not a byte slice | a byte slice of the file works, with a region-aware parser |
| WIRE replication | unchanged (§13: the publisher uses the read API) | unchanged protocol; the publisher's view is A's | unchanged protocol; the publisher's view is B's |
| locking (§8) | `flock` on the file | a lock on the directory: `flock` on a directory descriptor, or a lock file inside it, which on Windows needs its own scheme | as C |
| crash recovery | as built, checked by crash replay, the simulation and TLA+ | per file as C, plus the directory: a file created, a relocation commit, an unlink and a directory sync, any of which a crash can split; open must remove files no index names | per region, plus a reuse half written: a region whose header is new and whose records are not, which an open must tell from damage (the ring draft's open searches the region for a record that checks under the new header) |
| TLA+ (`spec/tla`, 1,568 lines) | as built | a new model: `V6.tla` models one file of cells; files, directory operations and cleaning are new; `Rebase.tla`'s rename and directory sync is the nearest part | a new model of reuse; the ring draft has a plan and its mutations |
| simulation (`src/archive/v6/sim`, 4,952 lines) | as built | its filesystem already models a directory (renames, creates, removals, durable after a directory sync, `fs.rs`); the harness, oracle and directed cases are rewritten | the filesystem fits; the oracle is rewritten for reuse |
| conversion from v5 (`src/archive/convert`) | as built | writes the dense single-file form, which A's writer would take over on its first write open, or a directory | writes the region layout |
| punching, carry, rebase (§10.1 to §10.6) | as built | all three go; cleaning replaces them; the zeros after the log (§10.1) stay for the head file | all three go; cleaning replaces them; the zeros after the log do not hold in a reused region (above) |

## What each option does to 0.9.0's date

The lead estimated 2 to 3 weeks for C and 5 to 8 for A or B.

**C: about 2 to 3 weeks, as the lead says.** What is left is not a format
change: W1 and W2 from the shipping entry, a decision on the carry for
a linear recording that ships, and the freeze review. Nothing below is
rewritten.

**A: about 7 to 10 weeks.** It rewrites FORMAT-v6 §2.1 (`ref` with a file
number), §2.4 (the end of the log per file), §4.1 and §4.2 (an index
across files, open over a directory), §8 (locking a directory), §9
(create a directory and sync it), §10 whole (cleaning in place of punch,
carry and rebase), §11 (copies of a directory, and the export), §12.1 and
§12.3 (views across files and unlinked files), §12.4 (the browser reader
reads only exports) and §14 (conversion). It needs a new TLA+ model, a
reworked simulation harness, crash replay on ext4 and xfs over directory
operations, and rezolus changes wherever a live archive is a path to a
file (opening it, copying it, dumping a hindsight buffer, uploading). It
also keeps the dense single-file v6 form for exports, so the reader code
for both stays. I put it above the lead's range because of the last two
points.

**B: about 6 to 10 weeks.** It rewrites §2.3 (a region header), §2.4 (the
synced test, which cannot rest on zeros after the log), §4.2, §10 whole,
§12.1 and §14. The ring draft is a start: 1,803 lines of specification,
22 choices for the owner, three review passes (23 findings from the two
fresh reviewers alone) answered on paper,
nothing implemented or model-checked. It needs the cleaner the draft
leaves out, a new TLA+ model and the simulation's oracle.

## Could A or B come later, after C ships as 0.9.0?

**A, yes, as a live layout.** A finished recording in A is exported to
the single-file form, so finished recordings would stay v6 files that a
0.9.0 reader opens. Only live archives would change: a later build would
write a directory where 0.9.0 wrote a file. A 0.9.0 reader given a
directory fails at open (it is not a file) rather than misreading it.
What it would cost rezolus users: a release of rezolus that opens and
copies directories; live archives (hindsight buffers, recordings in
progress) not readable by an older rezolus; and two formats to support
in dendro. hindsight creates a new buffer at every start and never
reopens an old one (rezolus `src/hindsight/mod.rs`, as the ring draft
reads it), so nothing needs converting there.

**B, yes, if the freeze keeps the hook.** A 0.9.0 build already refuses a
header whose reserved `u16` after `format_version` is not zero
(`UnsupportedFeature`, `src/archive/v6/log.rs`, at "a non-zero reserved
field in the header"), so a later region layout can set it and old
readers refuse rather than misread. FORMAT-v6 §14.6 does not yet say that
such a field may change the framing of the records after the header; the
ring draft asks for that amendment: "a header field that every 6.0
reader refuses at open step 1 may change the framing of the records after
the header". Writing it into §14.6
before the freeze costs one paragraph and keeps B a 6.x change. Without
it, B is version 7, with a copy-forward as v6 had (§14).

## Recommendation

1. **Ship C as 0.9.0, by judgement, on the schedule and the one-file
   requirement.** A and C each fail their committed rule and each pass
   with one setting changed (cleaning target 1.25 for A, which was
   committed as sensitivity; the carry off for C, which was not). B fails
   at every setting. On allocated bytes A at F = 1.25 is within the
   gate of C, so bytes do not choose between them. Two things do. C is
   about 2 to 3 weeks from 0.9.0 and A about 7 to 10, since A rewrites
   most of FORMAT-v6, the TLA+ model and the simulation's harness. And C
   keeps one file in every state, while A breaks it while open and after
   a crash. If the owner keeps the requirement, A is out whatever its
   bytes. If the owner drops it, the schedule still favours shipping C
   now and taking A later as a live layout (item 4, and "Could A or B
   come later").
2. **Before the freeze, decide the carry for a linear recording that
   ships.** As measured, C fails its own upload gate (condition 2): 27.7
   times the dense copy uploaded, against 20. With the carry off it is
   17.0 times, at 2.9% more allocated, with no rebase. That is a writer
   policy, not a format change, so it need not block the freeze, but the
   shipping entry's byte estimates (about 12 GB at 24 hours, by
   extrapolation from I2) assumed a recording that appends about what
   this one appends with the carry off. Check it on a real `rezolus record` run before
   deciding.
3. **Before the freeze, add the header-field rule to §14.6**, so that B
   can come as 6.x if it is ever wanted.
4. **If the owner drops the one-file requirement, A is the option to
   design next, as a live layout after 0.9.0, not before.** It writes
   about half C's bytes with the carry on (488 to 495 MB an hour at
   16 MiB, against 866 to 971) and 0.77 to 0.94 times C's with it off
   (584 and 644 in the buffers, 543 in the linear recording); most of the
   gap is C's carry and its post-retention indexes. It needs no punching, no rebase, no deadline and no punch floor, ships
   closed files as they are, and works the same where punching is
   refused, though it needs an unlink floor to ship (S3 section). Its
   allocated bytes settle near F times its live bytes, and its live bytes
   are above C's (167 MB against 154 at 4 hours): 1.18 times C at 4 hours
   at F = 1.25, and 1.13 times at the best target tried after the fact. A
   lower target is not better by itself (F = 1.1 at 16 MiB is worse than
   1.25). A design should choose F with that in mind, lower A's live floor
   (a carry inside the head file), and be measured on SystemsLab against
   C, not in this model alone.

## What this does not show

- A and B are a model. It reproduces C's live content and commit bytes,
  not a writer's behaviour: no failed syncs, no preallocation, no zeros
  after the log, no filesystem allocation. Each of those would add bytes
  to A and B.
- Model choices that raise A's and B's figures: a record stays live
  until an `Index` covers it, and the model writes one only every 16 MiB
  (C also writes one when 4 MiB becomes punchable), so up to 16 MiB of
  dead records count as live, and through F up to about 1.5 times that in
  allocated bytes (estimated by the review at 10 to 15 MB at 4 hours,
  which would leave A at about 225 MB, still above 1.25 times C); and an
  open segment whose records are all dead is not freed until it closes.
- Model choices that lower B's figures: B's file is taken to shrink when
  its top region frees (truncation the sketch does not specify), and B's
  region headers and the ring draft's full `Index` at each region start
  are not counted.
- The dense copy at close is estimated as the live bytes; no
  `snapshot_into` was run on these files.
- C's figures are one run each on APFS; allocated bytes vary by about
  2 MB between identical runs at 15 minutes.
- C's allocated figure is `sys::allocated_bytes` on the archive's own
  handle (`space_report`, `src/archive/v6/writer.rs`). It never includes
  `<path>.dendro-rebase`, which grows during a rebase to the live bytes,
  about 138 MB per rebase at 4 hours. So C's bracketed maximum, 182.0 MB
  at 4 hours, understates its peak on disk, which during a rebase can be
  up to about 138 MB more; A's and B's maxima count every byte they hold.
  C's means leave that file out too, for as long as each rebase runs,
  which this replay did not measure.
- The replay is the hindsight shape for all three workloads, including
  the linear recording; a `rezolus record` run has other rates
  (about 490 MB an hour appended on Gate 2's I2, against 893 here with
  the carry).
- No stream in the replay never seals, so the unbounded rewrite of such
  a row is stated from the rules, not measured.
- The cleaning rule is one rule. A cleaner that picked victims by age and
  live fraction together (cost-benefit, as in log-structured file
  systems) could do better than "fewest live bytes"; not tried.
- Schedules are estimates from the list of sections and components each
  option rewrites, not from built work.
- Prometheus, Thanos and Litestream claims are quoted from the pages
  named above as fetched on 2026-12-16. Litestream's current "How it
  works" (litestream.io) describes v0.5, which holds "a long-running
  read transaction to prevent any other process from checkpointing and
  restarting the WAL file", the same idea as the shipping entry's punch
  floor; its earlier generations and shadow WAL are replaced by LTX files
  and were not checked.

## Reproducing

The input is `src.dendro` of the I4 recording (SHA-256 above), in an
external directory `$M/input`.

C, from the hindsight-carry entry's probe at faff172 (and, for the
carry-off run, with `no-carry.patch` applied as well):

```sh
git apply docs/journal/2026-12-14-hindsight-carry/measure.patch
(cd docs/journal/2026-12-14-hindsight-carry/probe &&
    cargo build --release --bin replay_carry)
cp "$CARGO_TARGET_DIR/release/replay_carry" "$M/replay_carry-main"
git apply -R docs/journal/2026-12-14-hindsight-carry/measure.patch
R="$M/replay_carry-main $M/input/src.dendro"
DENDRO_MEASURE_INDEX=1 $R 1800 108000 900 $M/c-15m.dendro 60 2> $M/c-15m.trace
DENDRO_MEASURE_INDEX=1 $R 57600 108000 14400 $M/c-4h.dendro 300 2> $M/c-4h.trace
DENDRO_MEASURE_INDEX=1 $R 86400 108000 86400 $M/c-24h.dendro 3600 2> $M/c-24h.trace
docs/journal/2026-12-14-hindsight-carry/analyze.sh $M/c-15m.trace 0.25
docs/journal/2026-12-14-hindsight-carry/analyze.sh $M/c-4h.trace 8
```

The 24-hour figures are the run's `end:` line and the sum of its
`MEASURE_RECORD` lengths by kind and tag over the whole trace. The
outputs of these runs, and the `awk` lines that sum the traces by kind
and tag, are in `c-results.txt`.

A and B:

```sh
(cd docs/journal/2026-12-16-segments-versus-rebase/probe &&
    cargo build --release --bin segmodel)
docs/journal/2026-12-16-segments-versus-rebase/grid.sh \
    "$CARGO_TARGET_DIR/release/segmodel" "$M/input/src.dendro" > grid.out
docs/journal/2026-12-16-segments-versus-rebase/tab.sh grid.out
```

`grid.out` reproduces `model-results.txt` exactly: the model has no
randomness. The F = 1.1 and 4 MiB rows are `segmodel` with those arguments
(`posthoc.txt`).
