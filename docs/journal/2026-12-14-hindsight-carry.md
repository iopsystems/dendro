---
status: implemented
opened: 2026-12-14
updated: 2026-12-14
---

# Carrying live rows forward at hindsight scale

A SystemsLab comparison of `rezolus hindsight` buffers on v5 and v6
([2026-12-11-hindsight-v5-v6](2026-12-11-hindsight-v5-v6.md)) measured v6 at
about 1.55x v5's allocated bytes with a 15-minute lookback. Segment bytes
were equal. v6 held 28.8 to 31.6 MB of records with at least one live row,
and the live rows in them were 6.6 to 8.6 MB; v5 holds the same rows in 6.5
to 9.5 MB.

FORMAT-v6 §10.4's `CarryRows` restates live rows so the records that held
them die. It fired only when those records exceeded max(64 MiB, 4 x the live
rows' bytes). 30 MB is below 64 MiB, so it never fired in that buffer.

This entry finds why the records stay live, changes the condition, and
measures both sides by local replay: allocated bytes, and bytes appended.

## Why the records stay live

The replay (below) follows rezolus hindsight's storage adapter: 112 streams
from a real 4-hour recording, a row per stream per tick at the stream's
rate, first seals at the seal policy's stagger (about 150 to 300 ticks),
then a seal every 300 ticks per stream, and two retention passes per tick.
Every `sample` ticks it notes, from its own seal schedule, which streams
hold the oldest unsealed row.

At 15-minute retention, before the change, over the measured half:

- The oldest live tick record was on average 272 ticks old (`HOLD` age).
- About 5 streams had an unsealed row within 5 ticks of it, and they held
  2.5 MB of the 16.8 MB of unsealed rows.
- 88 of 112 streams had unsealed rows at the end; none was past the
  retention cutoff, since every stream seals within 300 ticks and retention
  is 900.

So the oldest records are not held by unsealed streams that never seal,
nor by rows waiting on retention. They are held by rows above the floor
waiting on a seal that is at most 300 ticks away. Each stream seals every
300 ticks at its own phase, so at any tick some stream is about to seal
and still has a row in a record about 300 ticks old. Tick records stay live
for about 300 ticks while each stream's live rows go back about 150 ticks
on average. The records then hold about twice the live rows in the replay
(30.3 MB for 16.8 MB) and about four times on SystemsLab, where the rows
were smaller (6.6 to 8.6 MB) and the records the same size.

## A second cause: carries pinned their records

The first build of the new condition cut the row-holding records but left
allocated bytes higher, because other live bytes rose from 1.1 to 17.4 MB.
The writer pinned the record that each stream's `Streams.carry` names, as
it pins a segment's record. A carry's record therefore stayed live until the
stream was carried again or reset, long after its rows were sealed.

Open does not read that record. It applies `Streams.carry`'s offset and
`through_ts` to the rows of the records `LiveRecords` lists (§5.1,
`Stream::admits`), and the index stores both values. The pin was removed,
so a carry's record is now live only while it holds a live row. FORMAT-v6
§8.1 no longer lists `Streams.carry` among the records whose blocks open
keeps.

## The condition

Carry when the records holding only live rows exceed 8 MiB and exceed 1.5 x
what a carry of every live row writes: the rows' bytes, plus 32 bytes per
row (`ts`, `wall_offset`, the 16-byte blob reference) and 25 bytes per
stream with a live row (the operation's code and length, `source_id`,
`stream_id`, `through_ts`, `count`).

- The per-row and per-stream bytes keep a carry's own records under the
  bound. Without them, a stream of 16-byte rows carried at 1.5x would write
  a record of 48 bytes per 16 bytes of row and make the next carry due at
  once.
- The floor covers the framing of each record, which neither count
  includes, and keeps a buffer with a few MB of such records from carrying
  (see "The floor").
- The loop stops when the condition no longer holds, when the oldest
  record holding a live row is one this check wrote (every live row has
  then been carried), or after 64 carries in one commit.

Two versions before this one were wrong:

- One also stopped when a carry did not shrink the total. Carrying the one
  stream that holds the oldest record can write more than that record
  frees, because the stream's other rows sit in records other streams still
  hold, so the total falls only after several carries. The new
  `tests/space.rs` test failed on that version (at tick 63, 1,538,592
  bytes of records for 977,600 bytes to carry).
- The first build of the 1.5x condition counted 32 bytes per row and
  nothing per stream. A review found that many streams each holding one
  row under about 18 bytes make every carry's record exceed the bound, so
  each commit ran 64 carries. The unit test
  `a_carry_of_single_small_rows_does_not_repeat` (300 streams of one 1-byte
  row) reproduces it: one small commit appended 567,760 bytes on that
  build. With the stop at this check's own carries and no per-stream bytes,
  it appended 17,944 bytes; with both, it passes.
- The second build counted every record holding a live row, including
  records that also hold a segment or a document. Carrying such a
  record's rows does not free it, so the carries only appended bytes. See
  the next section.

## Records that hold other content

A review built a workload where each tick is one transaction holding a
64 KiB row of stream `s`, sealed every 50 ticks, and a 512 KiB segment of
stream `t`; 400 ticks, 100 ticks of retention. Every record holding a live
row of `s` also holds a segment of `t` that retention keeps for 100 ticks.
ee26c30 appended 236,155,832 bytes with a peak of 59.6 MB live; the second
build, with a 1 MiB floor, appended 522,899,048 bytes (2.22x) and peaked at
62.6 MB live.

The trigger now counts only records that hold live rows and nothing else
(`Rec::rows_only` in `src/archive/v6/space.rs`), the set `space_stats`
already reported as `wal_record_bytes`. The set is kept as a record's row
and other pins change, so a record joins it when its segment is dropped.
Each carry starts from the oldest record in that set. A carried stream's
rows in records that also hold other content are rewritten too; those
records stay live until their other content dies.

`tests/space.rs`, `rows_in_records_that_also_hold_a_segment_are_not_carried`,
is that workload. It requires the log to be under 1.05 x the tick commits'
bytes. With the second build's `space.rs` it appended 496,633,576 bytes at
a 1 MiB floor and 279,711,064 at 8 MiB, against a bound of 247,726,080; it
passes now.

In the hindsight replay, rows and seals are separate commits, so the two
counts are equal (the after build's `MEASURE_SPACE` lines give the same
`row_records` and `rows_only`), and the 15-minute replay appends the same
bytes as the second build: 866,188,544 B/h against 866,187,328.

## The floor

The review measured the second build, with a 1 MiB floor, against
ee26c30 on small buffers: a hindsight-shaped buffer of 20 streams of
2 KiB rows appended 75% more, 40 streams of variable row sizes 85% more,
500 tiny streams beside one 32 KiB stream 16% more, and a never-sealed
stream beside a 64 KiB stream sealed every tick 155% more. In the first
of those, carries saved about 0.5 MB.

A sweep of the floor, with the shape of the hindsight test in
`tests/space.rs` (20 streams, each sealed every 50 ticks at staggered
phases, 200 ticks of retention, 600 ticks), means over the last 300 ticks
and bytes appended in them:

| Row | Floor | Live mean | Records holding only rows, mean | Appended |
| --- | --- | ---: | ---: | ---: |
| 2 KiB | no carry | 2,030,989 | 2,012,832 | 12,610,680 |
| 2 KiB | 1 MiB | 1,508,482 | 1,490,131 | 22,109,304 |
| 2 KiB | 4 or 8 MiB | 2,030,989 | 2,012,832 | 12,610,680 |
| 8 KiB | no carry | 7,953,805 | 7,935,648 | 49,526,160 |
| 8 KiB | 1 or 4 MiB | 5,896,533 | 5,878,176 | 87,015,840 |
| 8 KiB | 8 MiB | 7,953,805 | 7,935,648 | 49,526,160 |
| 16 KiB | no carry | 15,850,889 | 15,832,736 | 98,736,000 |
| 16 KiB | 1, 4 or 8 MiB | 11,747,259 | 11,728,902 | 173,551,200 |
| 32 KiB | no carry | 31,645,069 | 31,626,912 | 197,168,800 |
| 32 KiB | 1, 4 or 8 MiB | 23,448,715 | 23,430,355 | 346,588,800 |

In this shape a carry cuts the records by about 26% and raises bytes
appended by about 75%, at every size. The floor sets the largest buffer
that keeps its records instead. The replayed hindsight buffer's records
are 20 to 30 MB at 15 minutes; its replay gave the same appended bytes
(866,188,544 B/h) and the same live means at floors of 1, 4 and 8 MiB. The
floor is now 8 MiB: a buffer below it holds at most 8 MiB of such records,
of which a carry would save about a quarter.

## A stream that is never sealed

Beside streams sealed every tick, a never-sealed stream's rows keep every
tick record live, and they never die. Once 1.5 x the estimate passes the
floor, each carry rewrites all of that stream's rows, and the next carry
is due when the records have grown by half the estimate. Carries then
write about twice what the tick records add. A test with a 64 KiB stream
sealed every tick and a never-sealed stream, 3,200 ticks, bytes appended
and live bytes over the last 1,600 ticks:

| Never-sealed row | Floor | Appended | Live mean |
| --- | --- | ---: | ---: |
| 16 B | no carry | 212,420,624 | 158,216,484 |
| 16 B | 1 MiB | 231,841,728 | 1,045,481 |
| 16 B | 8 MiB | 215,485,848 | 4,742,749 |
| 1 KiB | no carry | 215,625,944 | 160,636,194 |
| 1 KiB | 1 MiB | 569,931,496 | 3,636,313 |
| 1 KiB | 8 MiB | 277,700,288 | 5,891,471 |
| 4 KiB | no carry | 225,603,672 | 168,010,952 |
| 4 KiB | 1 MiB | 621,652,808 | 12,838,948 |
| 4 KiB | 8 MiB | 523,225,904 | 12,838,783 |

(Appended is the whole log; live is the mean over the second half.) The
floor delays this cost but does not remove it: with 4 KiB rows the 8 MiB
floor appends 2.3x and the 1 MiB floor 2.8x what no carry appends, while
holding 13 MB live instead of 168 MB.

These two sweeps ran as scratch tests in `tests/space.rs` with
`CARRY_FLOOR` edited; they are not committed.

A sweep of the factor at 15-minute retention, all with the 1 MiB floor and
before the pin was removed, then after:

| Factor | Pin | Allocated mean | Live row records mean | Other live mean | Appended carry B/h | Appended total B/h |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| 1.5 | kept | 59,274,581 | 22,651,886 | 17,389,550 | 297,831,936 | 819,637,952 |
| 2.0 | kept | 58,109,133 | 25,507,907 | 14,320,907 | 215,558,752 | 728,385,312 |
| 2.5 | kept | 58,362,812 | 27,284,748 | 8,963,556 | 134,267,264 | 685,781,792 |
| 1.5 | removed | 42,487,535 | 22,651,886 | 1,132,964 | 291,906,784 | 873,302,624 |
| 2.0 | removed | 49,406,771 | 25,509,601 | 1,132,630 | 212,711,584 | 773,224,544 |
| 2.5 | removed | 49,543,031 | 27,284,748 | 1,132,229 | 137,248,736 | 700,670,464 |

These sweep runs used the loop guard that was later removed, and a tag that
counted a rebase's copied commits as carries. No rebase ran at 15 minutes.
Each row is one run. Allocated bytes on APFS vary by about 2 MB between
identical runs (see Results), so the sweep separates 1.5x from 2x and 2.5x
(about 7 MB) but not 2x from 2.5x. 1.5x was chosen: it gives the lowest
allocated size, and
the SystemsLab buffer's records were about 4x its rows, so the gain there
should be larger than the replay's.

## Results

Input: the 4-hour v5 recording of Gate 2's I4 (SystemsLab experiment
01a25837-6993-7149-76bd-1a3a9f8767d4, artifact
01a25914-2660-7313-0a15-88e59018aac6, `src.dendro` inside it), SHA-256
`d7b8eb2331f70d922f20cbb67619bb39d8433fc210056f67e1e0ecbd7f71c299`, the
input of [2026-12-11-retention-reclaim](2026-12-11-retention-reclaim.md).
The machine was a Mac on APFS with 4,096-byte blocks. Before is ee26c30, with
[measure-before.patch](2026-12-14-hindsight-carry/measure-before.patch).
After is this entry's final build (8 MiB floor, records holding only
rows), with [measure.patch](2026-12-14-hindsight-carry/measure.patch),
which also prints the records holding only rows.
These are byte counts. The replay writes nearly the same records each
run: appended totals of three of four runs per build agree within 1 KB
per hour, and the fourth before run appended 581,228,192 B/h against
584,202,720. Allocated bytes on APFS vary more: four runs of each build
at 15 minutes gave allocated means of 52.95 to 54.61 MB before and 43.60
to 45.08 MB after. The tables give one run each; at 4 hours there is one
run per build, so the allocated difference there (6%) has no measured
spread.

Each tick is one second of row time; a tick commit is about 108,000 bytes.
The 15-minute run is 1,800 ticks, sampled every 60 ticks in the last 900.
The 4-hour run is 57,600 ticks, sampled every 300 ticks in the last 28,800
(8 hours of row time). In both builds the measured half has rebases at
about ticks 32,000 and 46,500, so it covers one full cycle after the
first rebase and part of the next. Values are means over the samples, maximum in
brackets. Appended bytes are per hour of row time.

- allocated: `st_blocks` x 512, from `space_stats`;
- apparent: `st_size`;
- live: §10.7's `live_bytes`, split into segment blob bytes, live row
  bytes, the records holding a live row, and the rest (header, index,
  the other bytes of records holding segments); for the after build also
  the records holding only rows, which the trigger counts;
- appended: each record's length, by kind, with carry commits and a
  rebase's copy apart. The patches tag a record by the writer's `carrying`
  flag, so an `Index` written inside a carry's commit counts as a carry.

### 15-minute retention

| | Before | After |
| --- | ---: | ---: |
| allocated | 52,952,269 [65,486,848] | 43,606,289 [58,650,624] |
| allocated, mean of four runs | 53,646,131 (52,952,269 to 54,605,141) | 43,973,905 (43,604,378 to 45,075,388) |
| apparent | 195,182,241 [268,441,112] | 306,465,812 [419,430,488] |
| live | 40,276,141 [43,781,888] | 32,655,498 [42,065,344] |
| live: segments | 8,858,730 | 8,858,730 |
| live: rows | 16,774,172 | 16,774,172 |
| live: records holding a live row | 30,285,247 [33,177,336] | 22,663,802 [31,459,680] |
| live: records holding only rows | | 22,663,802 [31,459,680] |
| live: rest | 1,132,164 | 1,132,965 |
| appended: tick and seal commits | 432,332,864 | 432,377,408 |
| appended: carries | 0 | 308,637,760 |
| appended: indexes | 151,869,856 | 125,173,376 |
| appended: total | 584,202,720 | 866,188,544 |

Allocated bytes fall 18% on the four-run means, and bytes appended rise
48%.

### 4-hour retention

| | Before | After |
| --- | ---: | ---: |
| allocated | 261,044,864 [335,814,656] | 246,224,939 [324,558,848] |
| apparent | 1,395,749,545 [2,634,036,032] | 1,931,834,820 [3,724,550,072] |
| live | 240,749,062 [304,631,152] | 226,873,402 [291,827,464] |
| live: segments | 130,707,933 | 130,707,933 |
| live: rows | 12,717,743 | 12,717,743 |
| live: records holding a live row | 33,280,871 [38,612,984] | 19,908,400 [69,013,696] |
| live: records holding only rows | | 18,499,679 [19,166,104] |
| live: rest | 76,760,258 [140,763,343] | 76,257,069 [142,137,456] |
| appended: tick and seal commits | 432,258,644 | 432,302,239 |
| appended: carries | 1,385,199 | 317,743,548 |
| appended: indexes | 177,077,169 | 162,818,292 |
| appended: a rebase's copy | 34,621,223 | 36,318,638 |
| appended: total | 645,342,255 | 949,182,737 |
| rebases in the run | 3 | 4 |

Allocated bytes fall 6% and bytes appended rise 47%. The extra appends
make apparent size grow faster, and one more rebase ran over the whole
run, before the measured half.

The after build's maximum of 69 MB in records holding a live row follows
each rebase. The rebase's copy writes the live rows in one commit with
the live segments (about 67 MB), and the trigger does not count that
commit, since carrying its rows would not free it. The rows in it are
sealed or carried within about 300 ticks, and the commit stays live until
its segments are dropped. The mean (19.9 MB) is within 1.4 MB of the
records holding only rows.

These two builds predate the time-ordered rebase copy
([2026-12-14-time-ordered-copy](2026-12-14-time-ordered-copy.md)). With it,
the copy writes the live rows in a commit of their own, holding no segment,
so the trigger counts that commit and a later carry frees it. In one probe
of 20 streams of 16 KiB rows with staggered seals and a rebase at tick 150,
no carry fired at the rename, the first carry came at tick 161 and freed the
copy's rows commit, every row read back after reopen, and `verify` found the
file sound. The paragraph above and the last item below record the builds
measured here, not current behaviour.

## What this does not show

- The replay's live rows are about twice the SystemsLab buffer's for
  the same records (16.8 against 6.6 to 8.6 MB at 15 minutes), because it
  spreads each stream's rows evenly over ticks. The SystemsLab rerun
  measures the effect on the real buffer.
- Appended bytes rise by about half. The SystemsLab comparison measured
  v6's writer CPU at 0.16 to 0.23 of v5's; whether that holds with the
  extra carries is not measured here, and timings on this Mac are not
  evidence.
- The 4-hour "rest" of the live bytes, 77 MB on average and up to 141 MB,
  is the same in both builds and is not rows. It falls at each rebase.
  I have not decomposed it; one candidate is seal commits that hold several
  streams' segments and stay live until the last of them is dropped, with
  `/occupants` streams evicted 300 seconds later than the others. It is
  outside this change.
- The before build appended 1.4 MB/h of carries at 4 hours: one carry of
  about 5.6 MB after each of its rebases. The rebase's copy puts the live
  rows in a commit of about 67 MB that also holds segments, which is above
  the old 64 MiB floor, and the first commit after the rename carries the
  rows out of it (trace lines `MEASURE_RECORD 2 5635384 1` after the
  rebase's `MEASURE_RECORD 5 80 0`). That carry freed nothing, since the
  commit's segments keep it live. The after build does not count that
  commit and does not make this carry.

## Reproducing

From [the probe](2026-12-14-hindsight-carry/probe), with `MEASURE_DIR` an
external directory holding `input/src.dendro`, for each library build:
ee26c30 with `patch=measure-before.patch` and `build=before`, and the
final build with `patch=measure.patch` and `build=after`. ee26c30 does not
hold the probe; copy the probe directory into its tree at the same path.

```sh
git apply "docs/journal/2026-12-14-hindsight-carry/$patch"
(cd docs/journal/2026-12-14-hindsight-carry/probe &&
    cargo build --release --bin replay_carry)
cp "$CARGO_TARGET_DIR/release/replay_carry" "$MEASURE_DIR/replay_carry-$build"
git apply -R "docs/journal/2026-12-14-hindsight-carry/$patch"
```

Then, for `build` in `before` and `after`:

```sh
DENDRO_MEASURE_INDEX=1 "$MEASURE_DIR/replay_carry-$build" \
    "$MEASURE_DIR/input/src.dendro" 1800 108000 900 \
    "$MEASURE_DIR/$build-15m.dendro" 60 \
    > "$MEASURE_DIR/$build-15m.out" 2> "$MEASURE_DIR/$build-15m.trace"
DENDRO_MEASURE_INDEX=1 "$MEASURE_DIR/replay_carry-$build" \
    "$MEASURE_DIR/input/src.dendro" 57600 108000 14400 \
    "$MEASURE_DIR/$build-4h.dendro" 300 \
    > "$MEASURE_DIR/$build-4h.out" 2> "$MEASURE_DIR/$build-4h.trace"
docs/journal/2026-12-14-hindsight-carry/analyze.sh "$MEASURE_DIR/$build-15m.trace" 0.25
docs/journal/2026-12-14-hindsight-carry/analyze.sh "$MEASURE_DIR/$build-4h.trace" 8
```

The second argument of `analyze.sh` is the measured half's hours of row
time. The factor sweep rebuilt the after library with
`CARRY_FACTOR_HALVES` set to 3, 4 and 5 in `src/archive/v6/space.rs`, and
the floor check rebuilt it with `CARRY_FLOOR` at 1, 4 and 8 MiB.

## Verification

All in `tests/space.rs`.

`a_hindsight_buffer_carries_rows_from_mostly_dead_tick_records`: 20
streams of 16 KiB rows (large enough that the tick records pass the 8 MiB
floor), each sealed every 50 ticks at staggered phases, 200 ticks of
retention, 600 ticks. After each tick, the records holding only live rows
must be at most max(8 MiB, 1.5 x the carried bytes) plus 336 KiB (one tick
commit), and the other live bytes under 256 KiB. Every stream's live rows
are checked against the test's own model, and again after reopening, and
`verify` at full depth is sound. It fails on main's `space.rs` and
`writer.rs`, and with the floor at 64 MiB: at tick 51, 15,767,040 bytes of
records for 7,879,680 bytes to carry.

`a_stream_that_never_seals_does_not_keep_every_tick_alive`: a 16-byte
never-sealed stream beside a 64 KiB stream sealed every 10 ticks, 3,200
ticks. After each tick the records holding only rows must be within the
same bound plus one tick commit, and allocated bytes must stay under 40
MiB. It fails on main and with the floor at 64 MiB, at tick 129 (8,475,864
bytes of records for 596,354 to carry); with that check disabled, the
allocated bound alone fails at 84,410,368 bytes.

`rows_in_records_that_also_hold_a_segment_are_not_carried`: see "Records
that hold other content". It passes on main, whose floor never fires.

`streams_that_all_seal_need_no_carry` passes. With the `Streams.carry` pin
restored, the hindsight test fails at tick 51 with 6,770,032 live bytes
besides the tick records.
