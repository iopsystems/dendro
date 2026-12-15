---
status: implemented
opened: 2026-12-14
updated: 2026-12-14
---

# A rebase's copy in order of `last_ts`, in commits of 4 MiB

The [hindsight-rest entry](2026-12-14-hindsight-rest.md) (which decomposes the
live bytes at 4-hour retention that are neither rows nor segments) found
that a rebase's copy (§10.6 step 2, `dense::copy`) wrote each stream's
segments together in commits of up to 64 MiB. Each such commit stays
allocated in full until its newest segment leaves retention, about one
window after the rebase. In a replay of a 4-hour rolling buffer that held
about 70 MB of live bytes for no live content, and v6 allocated 1.39x
what v5 did. That entry measured a patch that orders the copy's segments
by `last_ts` and commits them in batches of 4 MiB. This entry records the
change built from it: the choice of batch size, the replays before and
after, how each of the trade-offs that entry listed is handled, and the
copy's commits left unsynced except for a write-back at each deadline
check and the full sync before the rename, which the owner decided after
review.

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

`LogWriter::create_rebase` creates the copy's writer with `durable` off,
so its commits are written without a sync. Before each check of the
deadline after the first, `Batcher::flush` calls `LogWriter::write_back`,
which syncs the file at `Durability::Commit`. `finish_rebase` writes the
`Index` (and `Closed` when closing), turns `durable` on, and syncs the
file at `Durability::Full` before the rename.

FORMAT-v6 §10.6 step 2 states the new order and record size, that the
copy's records are made durable only at step 3, and the write-back
before each deadline check. §11.2 defines the
snapshot layout separately. §14 says conversion writes the snapshot
layout.

## Batch size

Three candidates were replayed at 4-hour retention against main: 4, 8 and
16 MiB. The table is under "Replays" below.

| Batch | Allocated mean | Rest mean [max] | Rest in the copy's commits | Commits per copy | Deadline checks per copy |
| ---: | ---: | ---: | ---: | ---: | ---: |
| main (64 MiB, stream order) | 260,806,144 | 76,863,861 [140,847,023] | 69,943,330 | 3 | 3 |
| 4 MiB | 188,893,781 | 4,466,393 [5,968,312] | 3,092,745 | 34 | 3 |
| 8 MiB | 190,383,360 | 5,974,857 [9,584,400] | 4,601,210 | 18 | 3 |
| 16 MiB | 194,055,936 | 10,058,687 [17,728,420] | 8,663,432 | 10 | 3 |

The rest left in the copy's commits rises 1.49x from 4 to 8 MiB and 1.88x
from 8 to 16 MiB. Allocated bytes are 1.5 MB higher at 8 MiB, which is
inside the run-to-run spread (see "What this does not show"), and 5.2 MB
higher at 16 MiB, which is above it. A larger batch saves no deadline
checks, because the copy checks its deadline per 64 MiB of blobs, not per
commit (see below), and no syncs, because the copy's commits are not
synced (see below). It also saves no appended bytes: the copy's appended
bytes are 34.76 MB/h in all three. The only thing a smaller batch adds is
records: 34 commits per copy instead of 10, each with a record header. I
chose 4 MiB.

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

Written stream by stream, as on main, each copy commit held its streams'
segments from the oldest in retention to the newest, and stayed whole
until its newest segment left, about one retention window after the
rebase. In `last_ts` order the commits die in the order written, and at
most the commit straddling the cutoff is partly dead.

**The 5 s deadline is checked per 64 MiB, not per commit.** The rebase sets
the deadline on the new file's writer, and the writer checks it before a
commit. Checked before every commit, a copy in 4 MiB commits would check it
34 times instead of main's 3. `DeadlineGate` in `dense.rs` picks the
commits that check it: the first, and any commit that would take the blob
bytes committed since the last check past 64 MiB (`BATCH_BYTES`).
`Batcher::flush` clears the deadline on every other commit. So the 4 MiB
segment commits do not make the copy check more often per byte than main's
64 MiB commits did. `copies.sh` counts the checks from each replay's
records under that rule: 3 per copy in every build, the same as main. No
replay below abandoned a rebase (`rebases_skipped` 0 in all seven). A copy
past its deadline is still abandoned at the next check, at most 64 MiB
later, as on main.

The gating does not explain why the hindsight-rest entry's patch
abandoned rebases. That patch checked before every commit, and two of its
four runs at 4 hours abandoned a rebase, against none of six runs of
main on the same machine. Under this rule the checks of a 138.1 MB copy
land at 0, 67.0 and 132.0 MB, and the first abandoned run had written
111.7 MB, so the check at 132.0 MB would have abandoned it too if it was
still past the deadline. The likelier cause is that each of the patch's
34 commits was synced (next paragraph). I kept the gating for a different
reason: it keeps the deadline's tolerance where main has it, about
64 MiB of copy past the deadline, so this change does not also change
which slow copies are abandoned. Checking every commit would enforce the
5 s more tightly; that is a separate decision about the deadline.
`a_copy_in_small_commits_checks_its_deadline_once_per_64_mib` and
`a_commit_over_64_mib_always_checks_the_deadline` test the rule; forcing
the check to false fails both, and forcing it to true fails the first.
Every rebase test in the suite runs with a zero deadline, so before these
tests neither mutation failed anything.

**The copy's commits are not synced one by one.** Each copy commit used
to be appended with a sync, as any commit is. Worked out from the
replay's commit counts (not counted in a run), that is 36 syncs of the
new file per rebase with 4 MiB commits (34 commits, the `Index`, and the
full sync before the rename), against 5 on main (3 commits, the `Index`
and the full sync); a closing rebase adds one for `Closed` on both. A
rebase's copy is not opened by anything before `finish_rebase` renames
it: readers open the archive by path, and the temporary file
`<path>.dendro-rebase` is only named by `create_rebase`, which removes a
stale one, and by the rebase's own cleanup. A kill before the rename
leaves that file and the old archive intact. So the full sync before the
rename is enough for durability, and the owner decided to drop the
others.
`a_rebase_syncs_its_copy_once_before_the_rename` (`src/archive/v6/tests.rs`)
counts the sync calls through the fault hook: none during the copy's
commits, exactly one between the start of `finish_rebase` and the rename,
whether closing or not, and one per commit after the rename. Three
mutations fail it: `durable: true` in `create_rebase`; no
`self.durable = true` in `finish_rebase` (the commit after the rename is
not synced); and no sync in `finish_rebase`. The test also asserts that
the sync before the rename is `Durability::Full`; with `Durability::Commit`
there it fails (`left: Some(Commit)`).

**The copy is written back at each deadline check after the first.**
With no sync until the rename, the deadline checks measured only writes
to the page cache. A 256 MiB copy finished inside 5 s on any device, and
the full sync then wrote it all back with no bound: about 13 s on a
device that writes 20 MB/s, where main would have abandoned the copy
near 5 s. So `Batcher::flush` now syncs the file before each check after
the first (`LogWriter::write_back`). The first check needs none: only
the header precedes it.

The sync is `Durability::Commit`. On Linux that is `fdatasync` and on
Windows `FlushFileBuffers`, the same call as `Full`. On macOS it is
`F_BARRIERFSYNC`, which returns once the data is written to the device
but does not flush the drive's cache, where `F_FULLFSYNC` does. The point
of this sync is to make the deadline count the device's write time, and
the write to the device is what `F_BARRIERFSYNC` waits for; the flush of
the drive's cache is left to the one full sync before the rename. The
write-back sync does not change `durable`, `unsynced` or the time of the
last full sync, and a failed one fails the copy, which is then abandoned
like any other failure before the rename.

Worked out from the code (not counted in a run): a 138 MB copy like the
replay's checks at 0, 67.0 and 132.0 MB, so it makes 2 write-back syncs
and the full sync, 3 syncs of the new file against main's 5. A 256 MiB
copy makes 3 write-backs and the full sync, 4.

The bound this gives: the deadline covers the copy up to its last check,
including writing it to the device. After the last check, at most about
64 MiB of blobs are read from the archive and written to the page cache
with the `Index` (and `Closed`), and the full sync writes them back, with
no deadline. On a slow device, reading and writing back 64 MiB at
20 MB/s take about 3.4 s each (computed). On macOS, `F_FULLFSYNC` also
waits for the drive to flush its cache, which can hold part of the
earlier copy; I have not measured how much that adds. A copy abandoned
at a check pauses the writer for about 5 s plus the commits since the
previous check and the write-back sync before that check, at most about
64 MiB read and written back.

`a_copy_that_writes_back_slowly_is_abandoned_at_its_deadline`
(`src/archive/store/space.rs`) copies 68 MiB of segments with a 2 s
deadline, through a fault hook that sleeps 2 s in each sync. The rebase
is abandoned with exactly one sync made, a `Commit`; the archive keeps
its `file_uuid` and no temporary file remains. With the delay off, the
rebase runs and its syncs up to the first `Full` are `Commit, Full`. With
the write-back removed from `Batcher::flush`, the copy finishes inside
the deadline, the delayed full sync runs after the deadline is cleared,
and the test fails at the `unwrap_err` of the first rebase.

The deterministic I/O simulation did not cover a power loss during a
rebase: its exhaustive power-loss workload was `[AddSource, Tick]`.
`exhaustive_power_losses_across_a_rebase` (`src/archive/v6/sim/tests.rs`)
adds `Rebase` after the tick, with no reader, and loses power at every
call that changes a file, with every crash image that keeps each file's
writes in call order: 205 runs. With the full sync moved after the
rename, it fails: after a power loss the archive's path holds a file
shorter than the v6 magic. The existing `exhaustive_power_losses` passes
under that mutation, since its workload does not rebase. The rebase in
this workload is `ArchiveMut::rebase`, which has no deadline, so the
write-back syncs are not exercised under power loss; they make nothing
durable that the protocol relies on.

Nothing else relies on a copy commit being synced. The space accounting
(`Space::on_commit`) and the punch after a commit do not look at
`durable`, and a punch in the temporary file needs no ordering against a
crash, since the file is discarded. `extends_ahead` is already off for
the copy (`index_at_close_only`). The deadline is checked before the
append, so it is unaffected. The deterministic I/O simulation
(`cargo test --features write,test-support sim`) passes. The
TLA+ rebase model (`spec/tla/Rebase.tla`) already models the copy as
synced once, at its final step, so it needs no change: the write-back
syncs make nothing durable that the model tracks, since a crash before
the rename discards the copy either way.

Timing, as local evidence on a loaded machine (load average about 40,
APFS), not as a threshold: a scratch test (not committed) built 16
streams of 128 segments of 64 KiB (128 MiB) and timed `db.rebase()` in a
release build, runs interleaved. The medians were 72 ms with the copy
unsynced (8 runs, 63 to 201 ms), 97 ms with 4 MiB commits each synced
(8 runs, 89 to 156 ms), and 99 ms with 64 MiB commits each synced (4 runs,
92 to 123 ms). The review of the previous version measured about 350 ms
against about 170 ms for 4 MiB and 64 MiB synced commits on its own
128 MiB build. The replays below ran before this change. It changes no
byte the copy writes (the records and their order are the same; only the
sync calls go), so their byte counts stand; I did not replay it to count
abandoned rebases.

## Test

`tests/space.rs::a_rebased_buffer_frees_the_copy_commits_in_time_order`
builds 16 streams of 48 segments of 64 KiB each (48 MiB), with each
stream's segments offset in time against the others'. It rebases, then
steps the eviction cutoff through the whole range. At every cutoff it
asserts that the live bytes not in live segments stay within 4 MiB (one
copy commit) plus 256 KiB for the header, index and metadata records. Those
records measure 44,784 bytes once every segment is dropped, and the
largest rest over the cutoffs is 4,031,472 bytes.

Mutations, each run against the test alone:

| Mutation | Result |
| --- | --- |
| the rebase calls `dense::copy` with `Layout::Streams` (main's layout) | fails at cutoff 680: 4,555,464 bytes over the 4,456,448 bound |
| `SEGMENT_BATCH_BYTES` = 64 MiB | fails at cutoff 680: 4,555,056 |
| `SEGMENT_BATCH_BYTES` = 8 MiB | fails at cutoff 680: 4,555,376 |
| `SEGMENT_BATCH_BYTES` = 5 MiB | fails at cutoff 680: 4,555,632 |

An earlier bound of 4 MiB plus 1 MiB let a 5 MiB batch pass (largest
rest 5,079,920).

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
with segments (1,408,721 bytes on average, 1,133,518 of them segments). The
carry build counts only records holding nothing but rows as records holding
a live row, so the rest above includes that commit less its segments.
`rest.sh` classes it as holding a live row. The class split above uses
`rest.sh`'s numbers. The other three runs agree within 1 byte, from
rounding of the means. The 8 and 16 MiB runs are in the batch-size table.
Their full output is reproducible with the commands below.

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
(0.6 MB) is inside the 2 MB run-to-run spread measured on this machine at
15 minutes by the hindsight-carry entry, which is not merged. No run-to-run
spread was measured at 4 hours. The appended difference is one fewer
`Index` in the run (743,480 bytes over a quarter hour of row time); the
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
here reproduces that. Its second and third copies in the measured half are
144.2 MB, with a third commit of 9,315,464 bytes, against 138.0 MB for main
and for its own first copy in the half. The extra bytes are live rows. Just
before those two copies, the carry build held 12.1 MB of live rows. Before
every copy in main and the 4 MiB build, and every copy after the first in
the combined run, the build held 5.07 to 5.37 MB. The live segments were
the same, within 0.7 MB. The copy writes every live row, so a rebase that
lands when more rows are unsealed writes a larger copy. I have not
established why the carry build's rebases land at those points. The
combined run's copies after its first (60.9 MB, before the measured half,
when less was live) are all 137.8 to 138.0 MB, and do not show it.

## What this does not show

- Every number is from one run per build on APFS, on a shared, loaded
  machine. Effects much larger than the run-to-run spread (allocated bytes
  vary by about 2 MB at 15 minutes, in the unmerged hindsight-carry entry;
  no spread was measured at 4 hours) are the ones to rely on. The 1.5 MB
  difference between 4 and 8 MiB is inside the 15-minute spread. The
  ordering 4 < 8 < 16 of the copy's rest is not: rest is a count of live
  bytes, and it does not vary between runs that append the same records.
- The only timings are the local rebase timings above, from a loaded
  machine. Whether a rebased file's scattered segments slow a reader of
  one stream is not measured.
- The replays ran with the copy's commits synced. The copy with the
  write-back at each check was not replayed. It writes the same records,
  so the byte counts stand. Whether it abandons more or fewer rebases
  than main under load was not measured; from the code, its checks fall
  at the same points of the copy as main's and each one follows a
  write-back of the copy so far, as main's followed a synced commit.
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
