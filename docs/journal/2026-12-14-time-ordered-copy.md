---
status: implemented
opened: 2026-12-14
updated: 2026-12-14
---

# A rebase's copy in order of `last_ts`, in commits of 4 MiB

The hindsight-rest entry (`2026-12-14-hindsight-rest.md`, which decomposes the
live bytes at 4-hour retention that are neither rows nor segments) found
that a rebase's copy (§10.6 step 2, `dense::copy`) wrote each stream's
segments together in commits of up to 64 MiB. Each such commit stays
allocated in full until its newest segment leaves retention, about one
window after the rebase. In a replay of a 4-hour rolling buffer that held
about 70 MB of live bytes for no live content, and v6 allocated 1.39x
what v5 did. That entry measured a patch that orders the copy's segments
by `last_ts` and commits them in batches of 4 MiB. This entry records the
change built from it: the choice of batch size, the replays before and
after, and how each of the trade-offs that entry listed is handled.

## The change

`dense::copy` takes a `Layout`:

- `Layout::Retention`, used by the rebase. Rows and caller rows first,
  as before. Then a flush, so the segments do not share a commit with
  them. Then every segment, sorted by `(last_ts, source, stream, seq)`, in
  commits of at most `SEGMENT_BATCH_BYTES` (4 MiB) of segment bytes, or one
  larger segment. Then a flush and the documents. A stream's segments do
  not overlap in time, so each stream's stay in `seq` order.
- `Layout::Streams`, used by `snapshot_into` and `serialize`: the old
  order and the old 64 MiB commits.

FORMAT-v6 §10.6 step 2 states the new order and record size, and why. §11.2
defines the snapshot layout separately. §14 says conversion writes the
snapshot layout.

## Batch size

Three candidates were replayed at 4-hour retention against main: 4, 8 and
16 MiB. The table is under "Replays" below.

| Batch | Allocated mean | Rest mean [max] | Rest in the copy's commits | Commits per copy | Deadline checks per copy |
| ---: | ---: | ---: | ---: | ---: | ---: |
| main (64 MiB, stream order) | 260,806,144 | 76,863,861 [140,847,023] | 69,943,330 | 3 | 3 |
| 4 MiB | 188,893,781 | 4,466,393 [5,968,312] | 3,092,745 | 34 | 3 |
| 8 MiB | 190,383,360 | 5,974,857 [9,584,400] | 4,601,210 | 18 | 3 |
| 16 MiB | 194,055,936 | 10,058,687 [17,728,420] | 8,663,432 | 10 | 3 |

The rest left in the copy's commits roughly doubles with each doubling of
the batch past 4 MiB. Allocated bytes rise by 1.5 MB at 8 MiB and by
5.2 MB at 16 MiB. A larger batch saves no deadline checks, because the
copy checks its deadline per 64 MiB of blobs, not per commit (see below).
It also saves no appended bytes: the copy's appended bytes are 34.76 MB/h
in all three. The only thing a smaller batch adds is records: 34 commits
per copy instead of 10, each with a record header. I chose 4 MiB.

The copy's first commit holds only the live rows and caller rows. In this
replay it is the largest of the copy's commits, 6.0 to 6.3 MB. It is below
the 64 MiB carry floor of §10.4, so no carry runs after the rebase, where
main carried those rows out once per rebase (1.4 MB/h).

## Trade-offs

**Reads of one stream are no longer contiguous in a rebased file.** Every
blob read goes through `Archive::read_blob` → `read_ref`
(`src/archive/store/mod.rs`), which makes one `read_vec_at` of exactly the
blob's `len` at its offset. A segment's data blob and its index blob are
separate reads in either layout. No reader coalesces adjacent blobs. So
the new order changes the offsets those reads land on, not how many reads
a stream's history takes or how many bytes they read. In this replay's rebased
files, consecutive segments of one stream are about 2.7 MB apart (a
window's 130.7 MB of segments over its 48 seal intervals) where they were
adjacent. Whether that costs anything depends on the
device and the page cache, and it is not measured here.

**`snapshot_into` and `serialize` keep stream order.** A snapshot is a
finished file: nothing drops segments from it while it is read, so the
reason for the new order does not apply to it. Stream order keeps one
stream's history together for a reader of the finished file. A writer that
opens a snapshot and runs retention on it frees its 64 MiB records only as
each stream's newest copied segment leaves the window, until its first
rebase writes the new layout. The dense unit test
`a_snapshot_keeps_each_streams_segments_together` checks that `serialize`
writes segments in `(stream, seq)` order when their `last_ts` order
interleaves the streams.

**Conversion keeps stream order too.** v5 to v6 conversion
(`src/archive/convert`) writes the snapshot layout in 64 MiB commits. A
converted rolling buffer therefore carries the old layout until its first
rebase, and holds dead copy bytes in that window as main did.

**The 5 s deadline is checked per 64 MiB, not per commit.** The rebase
used to set the deadline once on the new file's writer, and the writer
checks it before every commit. With 4 MiB commits that would be about 35
checks per copy instead of 3. The hindsight-rest entry's first patched run
abandoned one rebase under load, and more checks give a slow copy more
points at which to be abandoned. `Batcher::flush` therefore sets the
deadline only on the first commit, and on any commit that would take the
blob bytes committed since the last check past 64 MiB (`BATCH_BYTES`). On
every other commit it clears the deadline. `copies.sh` counts the checks
from each replay's records under that rule: 3 per copy in every build,
the same as main. No replay below abandoned a rebase (`rebases_skipped`
0 in all seven). A copy past its deadline is still abandoned at the next
check, at most 64 MiB later, as before.

## Test

`tests/space.rs::a_rebased_buffer_frees_the_copy_commits_in_time_order`
builds 16 streams of 48 segments of 64 KiB each (48 MiB), with each
stream's segments offset in time against the others'. It rebases, then
steps the eviction cutoff through the whole range. At every cutoff it
asserts that the live bytes not in live segments stay within 4 MiB (one
copy commit) plus 1 MiB for the header, index and metadata.

Mutations, each run against the test alone:

| Mutation | Result |
| --- | --- |
| the rebase calls `dense::copy` with `Layout::Streams` (main's layout) | fails at cutoff 800: 5,341,896 bytes over the 5,242,880 bound |
| `SEGMENT_BATCH_BYTES` = 64 MiB | fails at cutoff 800: 5,341,488 |
| `SEGMENT_BATCH_BYTES` = 8 MiB | fails at cutoff 800: 5,341,808 |

The test stops at the first cutoff over the bound. With stream order the
rest would go on growing toward the 48 MiB copied.

## Replays

### Method

The probe, `measure.patch`, `rest.sh` and `analyze.sh` are the
hindsight-rest entry's, in `docs/journal/2026-12-14-hindsight-rest/`, used
unchanged. [copies.sh](2026-12-14-time-ordered-copy/copies.sh) is new. For
each rebase's copy in a trace it prints the commit count, the bytes, the
largest commit, and the deadline checks under the rule above. The input
is that entry's: `src.dendro` from SystemsLab artifact
01a25914-2660-7313-0a15-88e59018aac6 (`i4src-ext4-set4h.tar.zst`), SHA-256
`d7b8eb2331f70d922f20cbb67619bb39d8433fc210056f67e1e0ecbd7f71c299`. Each
build was replayed once, on APFS.

The builds, each with `measure.patch` applied:

- main: the base of this change, before it;
- 4, 8 and 16 MiB: this change with `SEGMENT_BATCH_BYTES` set to each;
- carry: the hindsight-carry change (the 1.5x carry trigger with the
  8 MiB floor, §10.4, not merged when this was measured), alone;
- carry + 4 MiB: the carry change merged with this one. The merge had no
  conflicts. `measure.patch` conflicts with the carry change's
  `Space::stats` in `src/archive/v6/space.rs`. I resolved it by keeping the
  patch's measurement block, followed by the carry change's own
  `wal_bytes` and `oldest` lines.

The 4-hour run is 57,600 ticks with a 14,400-tick window, sampled every
300 ticks over the last 28,800 (8 hours of row time). Every 4-hour run
has its first rebase before the measured half and two or more inside it.
That gives a full cycle from one rebase to the next inside the
measurement (main: rebases first seen at the samples at ticks 32,100 and
46,800; 4 and 8 MiB: 31,200 and 45,000). The 15-minute run is 1,800
ticks, sampled every 60 over the last 900.

### 4-hour retention

Means over 96 samples, maximum in brackets. Appended bytes are per hour of
row time. "Rest" is live bytes minus records holding a live row minus
segment bytes. Its split by provenance comes from `rest.sh`.

| | Main | 4 MiB | Carry | Carry + 4 MiB |
| --- | ---: | ---: | ---: | ---: |
| allocated | 260,806,144 [337,047,552] | 188,893,781 [197,656,576] | 245,339,691 [316,919,808] | 171,071,787 [183,128,064] |
| apparent | 1,395,924,480 [2,634,038,016] | 1,367,176,840 [2,474,649,600] | 1,931,134,307 [3,724,543,344] | 1,332,836,456 [2,357,214,944] |
| live | 240,852,657 [304,714,832] | 168,342,045 [169,985,280] | 226,873,402 [291,827,464] | 153,912,898 [155,683,952] |
| live: segments | 130,707,933 | 130,707,933 | 130,707,933 | 130,707,933 |
| live: rows | 12,717,743 | 12,717,743 | 12,717,743 | 12,717,743 |
| live: records holding a live row | 33,280,863 | 33,167,719 | 18,499,679 | 18,822,190 |
| live: rest | 76,863,861 [140,847,023] | 4,466,393 [5,968,312] | 77,665,790 [142,137,456] | 4,382,775 [5,876,453] |
| rest: the copy's commits | 69,943,330 | 3,092,745 | 76,025,554 | 3,119,155 |
| rest: the carry commit (`Streams.carry` pin) | 5,523,874 | 0 | 0 | 0 |
| rest: newest index, seal commits, header | 1,396,658 | 1,373,647 | 1,365,033 | 1,263,621 |
| appended: tick and seal commits | 432,258,264 | 432,258,457 | 432,301,764 | 432,302,558 |
| appended: carries | 1,412,283 | 0 | 317,610,118 | 324,136,347 |
| appended: indexes | 177,210,135 | 176,709,519 | 162,551,324 | 162,150,743 |
| appended: a rebase's copy | 34,621,223 | 34,758,772 | 36,318,638 | 52,124,487 |
| appended: total | 645,501,925 | 643,726,768 | 948,781,864 | 970,714,165 |
| rebases in the run | 3 | 3 | 4 | 6 |
| rebases abandoned | 0 | 0 | 0 | 0 |
| commits per copy in the measured half | 3 | 34 | 3 | 34 |

In the carry run, `rest.sh`'s classes sum to 77,390,587, which is 275,203
less than the rest above. That build's copy puts the live rows in a commit
with segments (1,408,721 bytes on average, 1,133,518 of them segments).
The carry build counts only records holding nothing but rows as records
holding a live row, so the rest above includes that commit less its
segments. `rest.sh` classes it as holding a live row. The class split
above uses `rest.sh`'s numbers. The other three runs agree to the byte.
The 8 and 16 MiB runs are in the batch-size table. Their full output is
reproducible with the commands below.

Against main, the 4 MiB build lowers mean allocated bytes by 71,912,363
(27.6%) and the maximum by 139.4 MB. Appended bytes are unchanged within
0.3%, with the same three rebases. These numbers reproduce the
hindsight-rest entry's patch run: the same rest to the byte (4,466,393),
and allocated within 11.4 KB. v5 (0.8.3) on the same replay allocated
188,293,803 on average (hindsight-rest entry), so the 4 MiB build is at
1.003x v5.

### 15-minute retention

Means over 15 samples, maximum in brackets.

| | Main | 4 MiB |
| --- | ---: | ---: |
| allocated | 54,071,296 [67,129,344] | 53,483,110 [66,240,512] |
| apparent | 195,182,785 | 195,182,837 |
| live | 40,276,141 [43,781,888] | 40,276,147 [43,781,888] |
| live: rest | 1,132,164 | 1,132,169 |
| appended: indexes | 151,869,856 | 148,895,936 |
| appended: total | 584,202,720 | 581,231,232 |
| rebases | 0 | 0 |

No rebase runs at 15 minutes, so the change should do nothing here, and it
does nothing. Live bytes agree within 6 bytes. The allocated difference
(0.6 MB) is inside the 2 MB run-to-run spread the hindsight-carry entry
measured on this machine. The appended difference is one fewer `Index` in
the run (743,480 bytes over a quarter hour of row time); the
hindsight-carry entry recorded the same two totals (581,228,192 and
584,202,720 B/h) across four runs of one build.

### With the carry change

Combined, the two changes allocate 171.1 MB on average: 30.3% below the
carry change alone, 9.4% below this change alone, and 0.91x v5. The rest
is the same as with this change alone (4.38 against 4.47 MB). The carry
change's saving is in the records holding a live row (18.8 against
33.2 MB).

The combined run rebased six times, against four for the carry change
alone and three for this change alone. A rebase while writing runs when
the apparent size passes 16 x the live bytes (and 1 GiB), with live bytes
at most 256 MiB (`src/archive/store/space.rs`, §10.6). This change lowers
live bytes, which lowers that threshold. The carry change appends about
1.5x as much per hour, so apparent size reaches the threshold sooner. In
the combined run, the rebases first show at the samples at ticks 33,000,
41,700 and 50,400, about 8,700 ticks apart. The carry change alone rebased
about 14,400 ticks apart. Its live bytes before a rebase were 219 to 226
MB, and its threshold was 16 x that. Each copy appends about 138 MB, so
the copy's appended bytes rose from 36.3 to 52.1 MB/h. The total rose
from 948.8 to 970.7 MB/h (2.3%). Every copy after the first in the
combined run checked its deadline 3 times, as in the others.

The carry change's copies are larger, as the hindsight-rest entry noted:
its third commit was 9.3 MB where main's was 2.5 to 3.1 MB. The carry run
here reproduces that. Its second and third copies in the measured half
are 144.2 MB, with a third commit of 9,315,464 bytes, against 138.0 MB
for main and for its own first copy in the half. The extra bytes are live
rows. Just before those two copies, the carry build held 12.1 MB of live
rows. Before every copy in main and the 4 MiB build, and every copy after
the first in the combined run, the build held 5.07 to 5.37 MB. The live segments
were the same, within 0.7 MB. The copy writes every live row, so a rebase
that lands when more rows are unsealed writes a larger copy. I have not
established why the carry build's rebases land at those points. The
combined run's copies after its first (60.9 MB, before the measured half,
when less was live) are all 137.8 to 138.0 MB, and do not show it.

## What this does not show

- Every number is from one run per build on APFS, on a shared, loaded
  machine. Effects much larger than the run-to-run spread (allocated
  bytes vary by about 2 MB at 15 minutes) are the ones to rely on. The
  1.5 MB difference between 4 and 8 MiB is inside that spread. The ordering
  4 < 8 < 16 of the copy's rest is not: rest is a count of live bytes, and
  it does not vary between runs that append the same records.
- No timings. Whether a 4 MiB copy commit costs more wall time per byte
  than a 64 MiB one, and whether a rebased file's scattered segments
  slow a reader of one stream, are not measured.
- The replay seals every stream every 300 ticks. The bound on the copy's
  rest (one commit straddling the cutoff, plus commits held by streams on
  a later cutoff, here `/occupants`) does not depend on the seal rates,
  since it follows from the `last_ts` order.
- A converted file and a snapshot reopened for writing keep the old layout
  until their first rebase.

## Reproducing

`MEASURE_DIR` is a directory outside the repository holding
`input/src.dendro`. The hindsight-rest entry's directory is `H` below. Build
each library with `measure.patch` and that entry's `probe` directory at
the same depth, as its "Reproducing" section does. Then:

```sh
H=docs/journal/2026-12-14-hindsight-rest
# for SEGMENT_BATCH_BYTES of 8 and 16 MiB, change the constant in
# src/archive/store/dense.rs before building
(cd $H/probe && cargo build --release --bin replay_carry)
cp "$CARGO_TARGET_DIR/release/replay_carry" "$MEASURE_DIR/replay_carry-$b"
```

In `MEASURE_DIR`, for `b` in `main`, `b4`, `b8`, `b16`, `carry` and
`carry-b4`, one at a time:

```sh
DENDRO_MEASURE_INDEX=1 REPLAY_DUMP=1 ./replay_carry-$b input/src.dendro \
    57600 108000 14400 $b-4h.dendro 300 > $b-4h.out 2> $b-4h.trace
```

and for `b` in `main` and `b4`:

```sh
DENDRO_MEASURE_INDEX=1 REPLAY_DUMP=1 ./replay_carry-$b input/src.dendro \
    1800 108000 900 $b-15m.dendro 60 > $b-15m.out 2> $b-15m.trace
```

From the repository, for each trace:

```sh
J=docs/journal/2026-12-14-time-ordered-copy
$H/analyze.sh "$MEASURE_DIR/$b-4h.trace" 8
$H/rest.sh "$MEASURE_DIR/$b-4h.trace" 14400 300
$J/copies.sh "$MEASURE_DIR/$b-4h.trace"
$H/analyze.sh "$MEASURE_DIR/$b-15m.trace" 0.25
$H/rest.sh "$MEASURE_DIR/$b-15m.trace" 900 60
```

The live bytes just before each copy, used for the copy sizes above:

```sh
awk '/^MEASURE_SPACE/ { last = $0 }
     /^MEASURE_RECORD/ { if ($4 == 2) { if (!c) print "copy:", last; c = 1 } else c = 0 }' \
    "$MEASURE_DIR/$b-4h.trace"
```
