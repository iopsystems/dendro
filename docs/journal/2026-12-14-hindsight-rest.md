---
status: resolved
opened: 2026-12-14
updated: 2026-12-14
---

# The live bytes at 4-hour retention that are neither rows nor segments

A companion entry on the §10.4 carry, "hindsight-carry" (not yet merged),
replayed a `rezolus hindsight` buffer locally and split a v6 file's live
bytes (§10.7's `live_bytes`) into segment blob bytes, live row bytes, the
records holding a live row, and the rest, which is everything else: live
bytes minus the records holding a live row minus segment bytes. At
15-minute retention the rest was about 1.1 MB. At 4-hour retention it was
76.8 MB on average and up to 140.8 MB, it fell at each rebase, and it was
about the same with and without an earlier version of that entry's carry
change. The replay's allocated mean at 4 hours was about 261 MB, of which
131 MB was segments.

This entry splits the rest by record and by what keeps each record live,
finds the mechanism, measures a fix without merging it, and measures a v5
file under the same replay.

## Method

The replay is `replay_carry` in [probe](2026-12-14-hindsight-rest/probe),
the companion entry's replay with one addition: with `REPLAY_DUMP=1`, it
asks the library for a dump of every live record at each sample. It takes
the streams, their row rates and their row sizes from a recording, scales
the row sizes to a target tick commit, and writes synthetic rows through a
v6 writer one tick (one second of row time) at a time, sealing and evicting
as a hindsight buffer does. Its input and settings are the companion
entry's: the 4-hour recording `src.dendro` (SHA-256
`d7b8eb2331f70d922f20cbb67619bb39d8433fc210056f67e1e0ecbd7f71c299`), 112
streams, a tick commit of about 108,000 bytes, a seal every 300 ticks per
stream, and two retention passes per tick, the second for `/occupants`
streams 300 ticks behind the first. The 4-hour run is 57,600 ticks, sampled
every 300 ticks over the last 28,800. The 15-minute run is 1,800 ticks,
sampled every 60 over the last 900.

[measure.patch](2026-12-14-hindsight-rest/measure.patch) adds trace
lines to the library, written to stderr when `DENDRO_MEASURE_INDEX` is set:

- `MEASURE_RECORD`: one per appended record, with its kind, length, file
  offset and whether it was appended by a carry or by a rebase's copy.
- `MEASURE_SPACE`: one per `space_stats` call, with live bytes, the bytes
  of records holding a live row, live row bytes and segment bytes. The
  writer thread calls `space_stats` after each retention pass
  (`reclaim_if_fragmented`), the library reaches `Space::stats` in a
  reclaim and at the start of each rebase, and the replay calls it at each
  sample. So the trace has about two per tick and none for the tick
  commits themselves.
- `MEASURE_REC`: with `REPLAY_DUMP=1`, `Space::measure_dump` writes one
  per record in the writer's table with status live, at each sample. The
  line has the record's offset, length,
  kind, and its row and other pin counts from `Space`. It also has what the
  catalog places in the record, found with `Space::holder` on each pin
  `stream_pins` and the caller runs produce: live segments (count, bytes,
  streams, how many are `/occupants` segments, oldest `first_ts`, newest
  `last_ts`), live rows, `Streams.carry` pins, `Streams.rows_from` pins and
  caller runs.

[rest.sh](2026-12-14-hindsight-rest/rest.sh) reads the trace. It tags each
record with how it was appended: `copy` for a rebase's copy, `carry` for a
carry commit, `append` for any other record. It then puts each live record
in one class:

- `header`;
- `index`: the newest index;
- `rows`: holds a live row (outside the rest);
- `seg`: holds a live segment and no live row; `seg-occupants-only` when
  every live segment in it is an `/occupants` segment;
- `pin`: holds only `Streams.carry`, `rows_from` or caller-run pins.

A record's share of the rest is its length minus the live segment bytes in
it. The sum over classes equals the rest computed from the `MEASURE_SPACE`
totals (live minus records holding a live row minus segment bytes) in every
run below. No record held both a live row and a live segment, so that
definition did not subtract any segment twice.

The library is main at 1532d0a with `measure.patch`, which has the §10.4
carry condition and the `Streams.carry` pin that the carry change removes.
All runs are local, on APFS. Run counts:

- v6 main at 4 hours: five runs, and a sixth made in review of this
  entry. Their allocated means span 260.90 to 261.29 MB. The rest and the
  carry commit's bytes differ between some runs by tens of KB (one rerun
  gave a rest of 76,863,861 against 76,823,511, with the copy's classes
  matching to the byte; the latest rerun gave 76,823,511 again). The
  tables use one run, and the trigger table below uses the latest rerun,
  which ran without the dump. The review's rerun, also without the dump,
  matched every live-byte figure in that table; its log lengths were
  1,065,128 bytes shorter.
- v6 with the time-ordered copy at 4 hours: three runs, and a fourth made
  in review. The first abandoned a rebase (below). The second, used for
  the tables, and the third, run without the dump and used for the rebase
  trigger below, had allocated means of 188,882,432 and 188,892,629 and
  rests of 4,466,393 and 4,466,392. The fourth, without the dump,
  abandoned its third rebase and had an allocated mean of 188.67 MB; its
  second rebase started at the same live bytes as the third run's.
- v6 main at 15 minutes, the carry build, and v5 at each retention: one run
  each.

## The rest, by kind and pin

Means over the samples, in bytes. "Main" is 1532d0a. The "carry build" is
an earlier version of the carry change, with a 1 MiB floor and counting
every record holding a row, with the same `measure.patch`. Its source is
not on main, and the final carry change (counting rows only, with an 8 MiB
floor) was not measured here.

| Record (how appended, class) | What keeps it live | 15 min, main: records | rest | 4 h, main: records | rest | 4 h, carry build: records | rest |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| rebase copy, `seg` | its live segments, the newest up to one window old | 0 | 0 | 2.0 | 67,495,696 | 2.9 | 76,152,645 |
| rebase copy, `seg-occupants-only` | `/occupants` segments, evicted 300 ticks after the others | 0 | 0 | 0.9 | 2,447,634 | 0.1 | 206,917 |
| carry commit, `pin` | `Streams.carry` of 88 streams; no live row | 0 | 0 | 1.0 | 5,483,524 | 0 | 0 |
| newest index | §10.2 | 1.0 | 743,825 | 1.0 | 1,067,891 | 1.0 | 1,066,508 |
| seal commit, `seg-occupants-only` | `/occupants` segments | 43.8 | 351,920 | 272.2 | 65,494 | 259.4 | 47,431 |
| seal commit, `seg` | its live segments | 120.2 | 36,275 | 986.9 | 263,112 | 941.7 | 250,983 |
| header | §10.2 | 1.0 | 144 | 1.0 | 160 | 1.0 | 160 |
| total, by class | | | 1,132,164 | | 76,823,511 | | 77,724,644 |
| the companion entry's rest, earlier version | | | 1,132,164 | | 76,823,511 | | 77,724,644 |

The last row is the companion entry's "before" and "after" as an earlier
version of it reported them, for main and the carry build above; these
runs reproduce them to the byte. The entry's current version, which
measures the final carry change, reports 76,760,258 before and 76,257,069
after. The carry build's newest index is counted across the
records that held it (an ordinary index, a copy's, or one appended during a
carry).

On main at 4 hours, the rebase's copy is 69.9 MB of the 76.8 MB (91%), the
carry commit held by `Streams.carry` is 5.5 MB (7%), and the newest index
is 1.1 MB. Seal commits hold 0.33 MB.

On the carry build the `Streams.carry` pin is gone, and the copy is 76.4 MB
of the 77.7 MB (98%). Its copies were larger (a third commit of 9.3 MB
where main's was 2.5 to 3.1 MB) and it ran four rebases instead of three,
so the copy's part grew by 6.42 MB where the pin's removal took away 5.5
MB. That is why the earlier version of the companion entry saw about the
same rest with and without that build. This holds for that build only; I
have not measured the final carry change, and I have not looked into why
that build's copies are larger.

At 15 minutes no rebase runs. The rest is the newest index (66%) and seal
commits whose only live segments are `/occupants` segments (31%).

## The first candidate: seal commits

The first candidate was that seal commits holding several streams'
segments stay live until the last of them is dropped, and that
`/occupants` segments, evicted 300 seconds later, keep them live longer.
The dump shows that this happens, but it accounts for little at 4 hours. A
typical seal commit is 108,472 bytes with 8 segments of 8 streams, one of
them an `/occupants` segment. While its segments are live, 660 bytes of it
are not segment bytes. Seal commits in this replay hold whole segments of
streams sealed on the same tick, so their segments leave retention
together, apart from the `/occupants` one. At 4 hours they hold 328,606
bytes of the rest (0.4%). At 15 minutes they hold 388,195 bytes (34%).

## Mechanism: the rebase's copy writes segments stream by stream

A rebase (§10.6 step 2, `dense::copy` in `src/archive/store/dense.rs`)
writes the live rows first and then every stream's segments, one stream
after another in `seq` order. It writes them in commits of up to 64 MiB of
blobs. In this replay a copy is three commits: about 67.6 MB (the live rows
and the segments of the first 26 streams), 67.3 MB (the next 62 streams)
and 2.5 MB (the last 25 streams). The counts add to 113 for 112 streams.
The copy closes a commit when the next segment would take it past 64 MiB,
wherever that falls; here one boundary fell inside a stream, so that
stream's segments are split between two commits.

Each of those commits holds every segment of its streams, from the oldest
in retention to the newest. Retention drops the oldest segments first, so
from the rebase on, each commit loses segments steadily while its newest
segments stay live for one more window. A record is dead only when it holds
no pin (§10.2), so each copy commit stays allocated in full until its last
segment is dropped, about one window after the rebase that wrote it.

In this replay the two large copy commits die just before the next rebase,
and their deaths are what let it run. Trigger 1 of §10.6
(`RebaseWhileWriting::trigger` in `src/archive/store/space.rs`) holds when
live bytes are at most 256 MiB (268,435,456) and the log is longer than
both 1 GiB and 16 times the live bytes. The writer thread checks it
between messages, before taking each one (§10.6), and one message can
hold several commits. In a rerun of the main replay without the dump,
from the `MEASURE_SPACE` lines around the third rebase:

| Point | Live | Log | Log / 16 | What stops trigger 1 |
| --- | ---: | ---: | ---: | --- |
| sample at tick 45,900 | 304,099,208 | 2,529,130,088 | 158,070,630 | live above 256 MiB |
| the copy's first commit dies, between ticks 45,900 and 46,200 | 238,694,152 (from 306,221,432) | 2,577,500,600 | 161,093,787 | live above log / 16 |
| sample at tick 46,500 | 238,703,832 | 2,632,067,728 | 164,504,233 | live above log / 16 |
| the copy's second commit dies, a few commits after tick 46,500 | 155,057,104 (from 222,372,208) | 2,634,028,952 | 164,626,809 | nothing |

The second copy commit dies in a retention pass, and the rebase starts
before the writer takes its next message; its own copy begins at offset
168 of the new file. The second rebase follows the same sequence: the
first copy commit dies between ticks 31,200 and 31,500 (live 306,924,784
to 239,415,248), the second just after tick 31,800 (222,319,976 to
155,016,752, against a log / 16 of 164,529,074), and the rebase starts
before the next message. So on main a rebase runs only once the previous
copy's two large commits are dead, about one window after it, and the
rest grows until then.

The copy's first commit at offset 168, in the file written by the third
rebase (at about tick 46,500), sampled every 600 ticks:

| Tick | Live segments | Streams | Live segment bytes | Rest | Age of newest segment (ticks) |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 46,800 | 1,219 | 26 | 60,520,138 | 7,145,542 | 313 |
| 47,700 | 1,141 | 26 | 56,538,451 | 11,127,229 | 1,213 |
| 49,500 | 985 | 26 | 48,575,077 | 19,090,603 | 3,013 |
| 52,500 | 725 | 26 | 35,302,787 | 32,362,893 | 6,013 |
| 55,500 | 465 | 26 | 22,030,497 | 45,635,183 | 9,013 |
| 57,300 | 309 | 26 | 14,067,123 | 53,598,557 | 10,813 |

The record is 67,665,680 bytes throughout. Its oldest content is always
about 14,998 ticks old, a segment whose `first_ts` is before the cutoff and
whose `last_ts` is not. It loses 52 segments, about 2.65 MB, every 600
ticks.

The five records holding the most of the rest at the sample where the rest
was largest (tick 31,200, rest 140,847,023 bytes, in the file the first
rebase wrote):

| Offset | Length | Class | Live segments | Streams | `/occupants` segments | Rest | Age of oldest / newest segment |
| ---: | ---: | --- | ---: | ---: | ---: | ---: | --- |
| 168 | 67,619,024 | copy, `seg` | 25 | 25 | 0 | 66,911,670 | 14,540 / 14,113 |
| 67,619,192 | 67,303,224 | copy, `seg` | 75 | 59 | 27 | 63,647,558 | 14,998 / 14,099 |
| 139,232,808 | 5,592,976 | carry, `pin` | 0 | 0 | 0 | 5,592,976 | none; 88 `Streams.carry` pins |
| 134,922,416 | 3,136,928 | copy, `seg` | 49 | 28 | 47 | 3,031,389 | 14,776 / 14,168 |
| 2,526,872,304 | 1,067,824 | newest index | 0 | 0 | 0 | 1,067,824 | |

The rest over the measured half, every 1,200 ticks (`SERIES=1 rest.sh`):

| Tick | Rebases so far | Rest | From the copy | From the carry commit | Other |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 29,100 | 1 | 121,846,612 | 114,678,612 | 5,592,976 | 1,574,864 |
| 31,500 | 1 | 75,942,392 | 68,673,308 | 5,592,976 | 1,675,948 |
| 32,700 | 2 | 20,855,604 | 14,114,116 | 5,635,384 | 1,105,944 |
| 36,300 | 2 | 53,412,293 | 46,518,740 | 5,635,384 | 1,258,009 |
| 41,100 | 2 | 96,823,674 | 89,727,531 | 5,635,384 | 1,460,599 |
| 45,900 | 2 | 140,232,328 | 132,933,649 | 5,635,384 | 1,663,135 |
| 47,100 | 3 | 18,098,236 | 11,449,577 | 5,555,280 | 1,093,219 |
| 51,900 | 3 | 61,517,621 | 54,666,427 | 5,555,280 | 1,295,754 |
| 56,700 | 3 | 104,918,399 | 97,864,486 | 5,555,280 | 1,498,473 |

The rest grows by about 9 MB per 1,000 ticks after a rebase: the rate at
which retention drops segment bytes from the copy (130.7 MB of segments over
a 14,400-tick window). At each rebase it falls to the bytes dropped since
the copy plus the copied rows.

The carry commit is the second part. After each rebase the copy's first
commit holds the live rows and exceeds §10.4's 64 MiB floor, so the first
commit after the rename carries the rows out (the unmerged
hindsight-carry entry saw this as one carry of about 5.6 MB per rebase).
On main, `Streams.carry` pins that carry's record (§8.1), so it stays live
after every row in it is sealed, until the next rebase. The
hindsight-carry change, not yet merged, removes that pin. The copied
rows left behind in the copy's first commit are part of the copy's rest
above.

## The fix: order the copy's segments by `last_ts`, in small commits

The order of §10.6 step 2 is not needed for a correct archive (FORMAT-v6
§10.6 says so). If the copy writes segments in order of `last_ts` across
all streams, each commit holds segments that leave retention at about the
same time, and the commit dies with its last one. Commits then die in the
order they were written, and at any time only the commit whose segments
straddle the cutoff is part dead, plus any commit kept by `/occupants`
segments in the 300 ticks after it. The batch size bounds what is left.
64 MiB is half this replay's segments, so the batch has to be smaller.

[time-ordered-copy.patch](2026-12-14-hindsight-rest/time-ordered-copy.patch)
is a measurement aid, not the change. It commits the rows before the
segments, sorts the segments by `(last_ts, source, stream, seq)` (each
stream's segments stay in `seq` order), and commits them in batches of at
most 4 MiB. With it applied over `measure.patch`, the same 4-hour replay
gives:

| | Main | Time-ordered copy |
| --- | ---: | ---: |
| allocated | 260,952,107 [335,945,728] | 188,882,432 [198,737,920] |
| apparent | 1,395,662,704 [2,634,037,640] | 1,367,525,490 [2,474,648,824] |
| live | 240,812,311 [304,714,832] | 168,342,045 [169,985,280] |
| live: segments | 130,707,933 | 130,707,933 |
| live: rows | 12,717,743 | 12,717,743 |
| live: records holding a live row | 33,280,867 [38,612,568] | 33,167,719 [33,325,696] |
| live: rest | 76,823,511 [140,847,023] | 4,466,393 [5,968,312] |
| rest: the copy's commits | 69,943,330 | 3,092,745 |
| rest: the carry commit | 5,483,524 | 0 |
| rest: newest index, seal commits, header | 1,396,657 | 1,373,648 |
| appended: tick and seal commits | 432,258,340 | 432,257,849 |
| appended: carries | 1,398,833 | 0 |
| appended: indexes | 177,076,966 | 176,842,855 |
| appended: a rebase's copy | 34,621,223 | 34,758,772 |
| appended: superseded records | 20 | 20 |
| appended: total | 645,355,382 | 643,859,496 |
| rebases in the run | 3 | 3 |

Values are means over the 96 samples, maximum in brackets; appended bytes
are per hour of row time. Mean allocated falls by 72.1 MB (27.6%) and the
maximum by 137.2 MB. Appended bytes are unchanged. The copy's rest is
about one 4 MiB commit: at the largest sample, the commit at offset
123,786,072 (4,196,144 bytes) held only 30 `/occupants` segments, 14,476
ticks old, and 3,358,208 bytes of it were not live segment bytes.

A first run of the patch, made while three other replays ran on the same
machine, abandoned one rebase at its 5-second deadline (`rebases_skipped`
1, 111.7 MB written to the abandoned copy). Its rest (4,061,658) and
allocated mean (188,576,128) were close to the run above. The copy checks
its deadline before each commit, so with 4 MiB commits it checks about 35
times instead of 3, and a slow copy is more likely to be abandoned before
it finishes. This machine's timing is not evidence of how often that
happens on a real host. Two of the four patched runs abandoned a rebase,
against none of the six 4-hour runs of main, all on this machine.

The fix is small and can be filed as it stands: about 30 lines in
`dense::copy` and a rewording of §10.6 step 2 ("each stream's in `seq`
order and streams contiguous"), plus a test that a rebased rolling buffer's
copy commits die as retention passes them. Points for whoever takes it:

- The copy's rows then sit in their own commit below the 64 MiB carry floor,
  so no carry runs after the rebase. With the `Streams.carry` pin gone (the
  unmerged hindsight-carry change) this matters less.
- What is left of the copy's rest is mostly one commit whose `/occupants`
  segments outlive the other segments in it by the 300-tick lag. A smaller
  batch, or ordering by when each segment leaves retention, would cut it;
  the library does not know the lag.
- A reader of one stream's history from a rebased file reads segments spread
  over the copy instead of one contiguous run. The `snapshot_into` copy
  (§11.2) uses the same `dense::copy`; whether to keep stream order there is
  a separate choice.
- The rebase trigger compares the log's length with 16 times the live
  bytes (`REBASE_WHILE_WRITING_LIVE_FACTOR`), between messages. Lower live
  bytes make it fire at a shorter log. On main, as shown above, the rebase
  waits for both large copy commits to die. With the patch, live bytes
  never exceed 256 MiB (the largest value in any `MEASURE_SPACE` line is
  173,470,464), and the trigger fires on the log's length alone. Live
  bytes average 168 MB at the samples but swing between about 150 and 173
  MB within each 300-tick seal cycle, and the trigger fires at the first
  check where the log exceeds 16 times the live bytes, near a low point.
  In the third patched run, the second rebase started with live
  152,148,088 and the log 2,473,078,896 (16 x live is 2,434,369,408), and
  the third with live 152,069,328 and the log 2,473,002,256. The patch did
  not add rebases: the samples first show the second and third rebases at
  ticks 31,200 and 45,000 with the patch, and 32,100 and 46,800 on main.

## v5 under the same replay

[probe-v5](2026-12-14-hindsight-rest/probe-v5) runs the same replay through
dendro 0.8.3's v5 writer, which deletes each evicted segment's row and hands
free pages back with `incremental_vacuum` when the free list passes its
threshold. It samples the database's and the `-wal` sidecar's allocated
bytes, the page and free-page counts, and segment bytes.

Means over the same samples, in bytes. The v6 columns are the runs above.
v5 ran once at each retention. Its allocated figure is the database file
plus the `-wal` sidecar; it leaves out the `-shm` sidecar
(`probe-v5/src/bin/replay_v5.rs`, lines 176-177), which the SystemsLab
comparison counted and which is tens of KB.

| | 15 min, v5 | 15 min, v6 main | 4 h, v5 | 4 h, v6 main | 4 h, v6 time-ordered copy |
| --- | ---: | ---: | ---: | ---: | ---: |
| allocated (v5: database and `-wal`) | 42,700,527 | 54,063,104 | 188,293,803 | 260,952,107 | 188,882,432 |
| segments | 8,858,730 | 8,858,730 | 130,707,933 | 130,707,933 | 130,707,933 |
| rows not yet sealed | 16,774,172 | 16,774,172 | 12,717,743 | 12,717,743 | 12,717,743 |
| v5: pages in use, less segments and rows | 7,464,962 | | 11,069,855 | | |
| v5: free pages | 906,581 | | 12,668,757 | | |
| v5: `-wal` sidecar, allocated | 8,502,750 | | 8,589,312 | | |
| v5: database allocated past its pages | 193,331 | | 12,540,203 | | |
| v6: records holding a live row, less the rows | 13,511,075 | | 20,563,124 | | 20,449,976 |
| v6: the rest | 1,132,164 | | 76,823,511 | | 4,466,393 |

v5's own overheads at 4 hours are the B-tree pages around the segments and
rows (11.1 MB), the free list that `incremental_vacuum` has not yet handed
back (12.7 MB), the `-wal` sidecar (8.6 MB) and 12.5 MB that APFS allocates
to the database file past its length. I have not looked into the last one;
on ext4 and xfs it may differ. In this replay v6 on main allocates 1.39x
v5 at 4 hours and 1.27x at 15 minutes. With the time-ordered copy, v6 is
0.31% above v5 at 4 hours (1.003x) in one local APFS run of each. That
comparison includes the 12.5 MB that APFS allocates past v5's database
file, which nothing here explains and which may differ on ext4 and xfs.

A v5 file has no equivalent of the copy's dead bytes. Segments are rows in
the `segments` table with their bytes inline; a retention pass deletes the
rows of the segments it drops, and SQLite frees their pages for reuse at
once. No live segment keeps a dropped segment's pages allocated, and v5 has
no rebase. The `/occupants` lag keeps the same segments in both formats, as
segment bytes. So the copy's part of the rest, about 70 MB at 4 hours, is
v6 overhead; the carry commit's 5.5 MB is v6 overhead on main and is
removed by the hindsight-carry change, not yet merged.

## What this does not show

- The fix was measured in the local replay only, on APFS. The SystemsLab
  buffers would show its effect on ext4 and xfs.
- The replay seals every stream every 300 ticks. A buffer whose streams seal
  at very different rates fills copy commits differently. The bound (the
  commit straddling the cutoff, plus `/occupants` stragglers) does not
  depend on the rates, since it follows from the order of `last_ts`.
- The fix was measured on main only, not together with the unmerged
  hindsight-carry change.
- A SystemsLab comparison of v5 and v6 hindsight buffers on ext4 and xfs,
  in another companion entry, "hindsight-v5-v6" (not yet merged), measured
  v6 at 1.21x v5's allocated bytes at 4 hours (243.4 against 200.7 MB);
  this replay gives 1.39x (261.0 against 188.3 MB). v5 roughly agrees
  between the two (200.7 against 188.3 MB), so the difference is on the v6
  side. The unmerged hindsight-carry entry notes that the replay's live
  rows are about twice the real buffer's (16.8 against 6.6 to 8.6 MB at
  15 minutes), because the replay spreads each stream's rows evenly over
  ticks. The records holding a live row carry 20.6 MB beyond the rows
  themselves at 4 hours (the v5 comparison table above). I have not
  measured whether that overhead scales with the live rows: at 15 minutes
  the replay had more live rows (16.8 MB) and less of it (13.5 MB). So I
  do not know how much of the gap between 1.39x and 1.21x the doubled rows
  explain. I do not know how much of the SystemsLab buffer's allocated
  bytes are copy commits. Each host recorded for 7 hours; I do not know
  how many rebases its 4-hour buffers ran.

## Reproducing

Set `CARGO_TARGET_DIR` to a directory of your own before building; the
commands copy the binaries from it. `MEASURE_DIR` is a directory outside
the repository holding `input/src.dendro`, from SystemsLab artifact
01a25914-2660-7313-0a15-88e59018aac6 (`i4src-ext4-set4h.tar.zst`).

```sh
J=docs/journal/2026-12-14-hindsight-rest
# main, and main with the time-ordered copy
git apply $J/measure.patch
(cd $J/probe && cargo build --release --bin replay_carry)
cp "$CARGO_TARGET_DIR/release/replay_carry" "$MEASURE_DIR/replay_carry-main"
git apply $J/time-ordered-copy.patch
(cd $J/probe && cargo build --release --bin replay_carry)
cp "$CARGO_TARGET_DIR/release/replay_carry" "$MEASURE_DIR/replay_carry-fix"
git apply -R $J/time-ordered-copy.patch
git apply -R $J/measure.patch
# v5, through dendro 0.8.3 from crates.io
(cd $J/probe-v5 && cargo build --release --bin replay_v5)
cp "$CARGO_TARGET_DIR/release/replay_v5" "$MEASURE_DIR/"
```

The carry build was the earlier version of the carry change described
above, with the same `measure.patch` applied and this entry's `probe`
directory copied in at the same depth, built the same way and run as
`carry` below. Its source is not on main, so that column cannot be rebuilt
from this repository.

Then, in `MEASURE_DIR`, for `b` in `main` and `fix` (and `carry`):

```sh
DENDRO_MEASURE_INDEX=1 REPLAY_DUMP=1 ./replay_carry-$b input/src.dendro \
    57600 108000 14400 $b-4h.dendro 300 > $b-4h.out 2> $b-4h.trace
DENDRO_MEASURE_INDEX=1 REPLAY_DUMP=1 ./replay_carry-main input/src.dendro \
    1800 108000 900 main-15m.dendro 60 > main-15m.out 2> main-15m.trace
./replay_v5 input/src.dendro 57600 108000 14400 v5-4h.dendro 300 2> v5-4h.trace
./replay_v5 input/src.dendro 1800 108000 900 v5-15m.dendro 60 2> v5-15m.trace
```

And from the repository:

```sh
$J/rest.sh "$MEASURE_DIR/main-15m.trace" 900 60 15
$J/rest.sh "$MEASURE_DIR/main-4h.trace" 14400 300 10
SERIES=1 $J/rest.sh "$MEASURE_DIR/main-4h.trace" 14400 300
$J/analyze.sh "$MEASURE_DIR/main-4h.trace" 8
# and the same three for fix-4h and carry-4h
$J/v5.sh "$MEASURE_DIR/v5-4h.trace"
$J/v5.sh "$MEASURE_DIR/v5-15m.trace"
```

The trigger figures come from runs of `main` and `fix` at 4 hours without
`REPLAY_DUMP=1` (the same command otherwise), read with
[trigger.sh](2026-12-14-hindsight-rest/trigger.sh):

```sh
$J/trigger.sh "$MEASURE_DIR/main-4h.trace"
$J/trigger.sh "$MEASURE_DIR/fix-4h.trace"
```
