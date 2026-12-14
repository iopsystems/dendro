---
status: resolved
opened: 2026-12-14
updated: 2026-12-14
---

# The live bytes at 4-hour retention that are neither rows nor segments

The [hindsight-carry entry](2026-12-14-hindsight-carry.md) replayed a
`rezolus hindsight` buffer locally and split a v6 file's live bytes (§10.7's `live_bytes`) into segment blob bytes, live row bytes, the
records holding a live row, and the rest. At 15-minute retention the rest
was about 1.1 MB. At 4-hour retention it was 76.8 MB on average and up to
140.8 MB, it fell at each rebase, and it was the same before and after that
entry's carry change. The replay's allocated mean at 4 hours was about 261
MB, of which 131 MB was segments.

This entry splits the rest by record and by what keeps each record live,
finds the mechanism, measures a fix without merging it, and measures a v5
file under the same replay.

## Method

The replay is the hindsight-carry entry's `replay_carry`, copied to
[probe](2026-12-14-hindsight-rest/probe) with one addition: with
`REPLAY_DUMP=1`, it asks the library for a dump of every live record at
each sample. The input, ticks, window and sample interval are that entry's:
the 4-hour recording `src.dendro` (SHA-256
`d7b8eb2331f70d922f20cbb67619bb39d8433fc210056f67e1e0ecbd7f71c299`), 112
streams, a tick commit of about 108,000 bytes, a seal every 300 ticks per
stream, and two retention passes per tick, the second for `/occupants`
streams 300 ticks behind the first. The 4-hour run is 57,600 ticks, sampled
every 300 ticks over the last 28,800. The 15-minute run is 1,800 ticks,
sampled every 60 over the last 900.

[measure.patch](2026-12-14-hindsight-rest/measure.patch) is the
hindsight-carry entry's patch plus two things:

- `MEASURE_RECORD` lines carry each record's file offset.
- `Space::measure_dump` writes one `MEASURE_REC` line per record in the
  writer's table with status live. The line has the record's offset, length,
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
it. The sum over classes equals the hindsight-carry entry's rest (live minus
records holding a live row minus segment bytes) in every run below. No
record held both a live row and a live segment, so that definition did not
subtract any segment twice.

The library is main at 1532d0a with `measure.patch`. Its §10.4 carry
condition and its `Streams.carry` pin are the hindsight-carry entry's
"before". These are byte counts from one run each. The replay appends the
same records on each run, unless a rebase misses its deadline (one did,
below). Otherwise only allocated bytes vary between runs on APFS (by about
2 MB at 15 minutes, per that entry).

## The rest, by kind and pin

Means over the samples, in bytes. "Main" is 1532d0a; "carry build" is
8ffcac3, the hindsight-carry change, with the same `measure.patch`.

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
| the hindsight-carry entry's rest | | | 1,132,164 | | 76,823,511 | | 77,724,644 |

The last row is that entry's "before" and "after"; both runs reproduce
them to the byte. The carry build's newest index is counted across the
records that held it (an ordinary index, a copy's, or one appended during a
carry).

On main at 4 hours, the rebase's copy is 69.9 MB of the 76.8 MB (91%), the
carry commit held by `Streams.carry` is 5.5 MB (7%), and the newest index
is 1.1 MB. Seal commits hold 0.33 MB.

On the carry build the `Streams.carry` pin is gone, and the copy is 76.4 MB
of the 77.7 MB (98%). Its copies were larger (a third commit of 9.3 MB
where main's was 2.5 to 3.1 MB) and it ran four rebases instead of three,
so the copy's part grew by 6.5 MB where the pin's removal took away 5.5 MB.
That is why the hindsight-carry entry saw about the same rest in both
builds. I have not looked into why that build's copies are larger.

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
and 2.5 MB (the last 25 streams).

Each of those commits holds every segment of its streams, from the oldest
in retention to the newest. Retention drops the oldest segments first, so
from the rebase on, each commit loses segments steadily while its newest
segments stay live for one more window. A record is dead only when it holds
no pin (§10.2), so each copy commit stays allocated in full until its last
segment is dropped. In this replay the next rebase comes first, about
14,700 ticks later.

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
commit after the rename carries the rows out (the hindsight-carry entry saw
this as one carry of about 5.6 MB per rebase). On main, `Streams.carry`
pins that carry's record (§8.1), so it stays live after every row in it is
sealed, until the next rebase. The hindsight-carry change removes that pin.
The copied rows left behind in the copy's first commit are part of the
copy's rest above.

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
happens on a real host.

The fix is small and can be filed as it stands: about 30 lines in
`dense::copy` and a rewording of §10.6 step 2 ("each stream's in `seq`
order and streams contiguous"), plus a test that a rebased rolling buffer's
copy commits die as retention passes them. Points for whoever takes it:

- The copy's rows then sit in their own commit below the 64 MiB carry floor,
  so no carry runs after the rebase. With the `Streams.carry` pin gone (the
  hindsight-carry change) this matters less.
- What is left of the copy's rest is mostly one commit whose `/occupants`
  segments outlive the other segments in it by the 300-tick lag. A smaller
  batch, or ordering by when each segment leaves retention, would cut it;
  the library does not know the lag.
- A reader of one stream's history from a rebased file reads segments spread
  over the copy instead of one contiguous run. The `snapshot_into` copy
  (§11.2) uses the same `dense::copy`; whether to keep stream order there is
  a separate choice.
- The rebase trigger compares apparent bytes with 16 x live bytes
  (`REBASE_WHILE_WRITING_LIVE_FACTOR`). Lower live bytes make the trigger
  fire at a lower apparent size. In this replay that did not add rebases:
  on main, live bytes before a rebase are above
  `REBASE_WHILE_WRITING_MAX_LIVE` (256 MiB), which blocks the trigger until
  a copy commit dies and live bytes drop (live was 304,099,208 at tick
  45,900 and 239,086,296 at 46,200; the rebase ran by 46,800). With the
  patch, live bytes stay near 168 MB and the trigger fires on apparent size
  alone. Both runs rebased at about the same ticks: the samples first show the
  second and third rebases at ticks 31,200 and 45,000 with the patch, and
  32,100 and 46,800 on main.

## v5 under the same replay

[probe-v5](2026-12-14-hindsight-rest/probe-v5) runs the same replay through
dendro 0.8.3's v5 writer, which deletes each evicted segment's row and hands
free pages back with `incremental_vacuum` when the free list passes its
threshold. It samples the database's and the `-wal` sidecar's allocated
bytes, the page and free-page counts, and segment bytes.

Means over the same samples, in bytes. The v6 columns are the runs above.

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
v5 at 4 hours and 1.27x at 15 minutes; with the time-ordered copy, 1.003x
at 4 hours.

A v5 file has no equivalent of the copy's dead bytes. Segments are rows in
the `segments` table with their bytes inline; a retention pass deletes the
rows of the segments it drops, and SQLite frees their pages for reuse at
once. No live segment keeps a dropped segment's pages allocated, and v5 has
no rebase. The `/occupants` lag keeps the same segments in both formats, as
segment bytes. So the copy's part of the rest, about 70 MB at 4 hours, is
v6 overhead; the carry commit's 5.5 MB is v6 overhead on main and is
removed by the hindsight-carry change.

## What this does not show

- The fix was measured in the local replay only, one run, on APFS. The
  SystemsLab buffers would show its effect on ext4 and xfs.
- The replay seals every stream every 300 ticks. A buffer whose streams seal
  at very different rates fills copy commits differently. The bound (the
  commit straddling the cutoff, plus `/occupants` stragglers) does not
  depend on the rates, since it follows from the order of `last_ts`.
- The fix was measured on main only, not together with the hindsight-carry
  change.
- The SystemsLab comparison
  ([2026-12-11-hindsight-v5-v6](2026-12-11-hindsight-v5-v6.md)) measured
  v6 at 1.21x v5's allocated bytes at 4 hours (243.4 against 200.7 MB);
  this replay gives 1.39x. I do not know how much of the SystemsLab
  buffer's allocated bytes are copy commits. Each host recorded for 7
  hours; I do not know how many rebases its 4-hour buffers ran.

## Reproducing

`MEASURE_DIR` is a directory outside the repository holding
`input/src.dendro`, from SystemsLab artifact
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

The carry build is 8ffcac3 with the same `measure.patch` (it applies
there), built the same way from a checkout of that commit with this entry's
`probe` directory copied in at the same depth, and run as `carry` below.

Then, in `MEASURE_DIR`, for `b` in `main`, `fix` and `carry`:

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
# and the same two for fix-4h and carry-4h
$J/v5.sh "$MEASURE_DIR/v5-4h.trace"
$J/v5.sh "$MEASURE_DIR/v5-15m.trace"
```
