---
status: resolved
opened: 2026-12-09
updated: 2026-12-10
---

# Crash replay: v6 recovery at every block-log entry on ext4 and xfs

## Goal

v6's crash safety ([FORMAT-v6](../FORMAT-v6.md)) assumes things about the
filesystem: what `fdatasync` and `fsync` persist, that an overwrite of
written zeros needs no metadata commit, and that punch, `ftruncate`,
`fallocate` and rename (followed by a directory fsync) are atomic. Gate 1
([2026-11-18-single-file-log-container.md](2026-11-18-single-file-log-container.md))
tested them through a fault model inside the process (the `LD_PRELOAD` shim
of [2026-12-02-fixed-v5-reject-arm](2026-12-02-fixed-v5-reject-arm/crashprobe/README.md))
and dendro's own `Faults`, which kill or fail a call but do not cut the
block stream below the filesystem. That model was wrong once already: it
treated any punch as freeing space on a full volume. This entry checks the
real kernel: it records every block write, flush and FUA a workload causes,
replays every prefix of that record, and checks the archive each prefix
leaves.

## Question, prediction, refutation

Stated in the SystemsLab context's description before the first run
(`context.md` in the harness directory):

- Question: on ext4 and xfs with default mkfs and mount options, does every
  prefix of the block log, cut at a flush or FUA entry or at any other
  entry, leave an archive that opens, verifies, holds every tick whose
  `sync` had returned before the cut, in order and with nothing more than
  the queued ticks past the last acknowledged one, and still does after
  `ArchiveMut::open` and close?
- Prediction: every point passes on both filesystems.
- Refuted by: any point where an acknowledged tick is missing, a read or
  verify fails, the archive does not open, or recovery loses rows a
  read-only open returned.

## Method

The harness is in [2026-12-09-crash-replay/](2026-12-09-crash-replay/README.md).
One command reruns it against any commit:

```sh
docs/journal/2026-12-09-crash-replay/submit.sh <commit> [label]
```

- Recording: the device-mapper target `log-writes` sits between the
  filesystem and a 1 GiB loop device and logs every write, flush, FUA and
  discard to a second loop device. The workload inserts a mark in
  the log (`dmsetup message ... mark`) after each call returns: `A<ts>`
  after a tick's `sync`, `e<cutoff>` before an `evict_before` and
  `E<cutoff>` after it and its sync, `F`/`J` after finalize and join, `C`
  after a conversion. dm-log-writes logs plain writes in completion order, each when the first
  flush sent after it completes; a FUA write when it completes; a mark when
  it is sent (`drivers/md/dm-log-writes.c` in v6.12). So every write that a
  flush covered before a call returned is logged before that call's mark. A
  plain write that no flush has covered yet is logged after any mark sent
  before the next flush. The workload's stdout, a copy of the marks, goes to a
  file off the recorded device.
- Replay: xfstests' `replay-log` (built from `src/log-writes/` at
  71641219a506) replays the log in order onto a third loop device. At each
  point a non-persistent dm snapshot of it is mounted with default options
  (so ext4's journal and xfs's log are replayed, as after a power cut), and
  a child process runs the check: `Archive::open`, `verify(Quick)`, every
  row read; `ArchiveMut::open` and drop; `Archive::open`, `verify(Full)`,
  every row read again. After unmounting, `e2fsck -fn` or `xfs_repair -n`
  runs on the snapshot.
- Points: every entry after the mark `start` (written after mkfs, mount and
  any setup) that is not a mark, plus the log's last entry, the mark
  `unmounted` (`replayprobe/src/main.rs`, `points.insert(e.len() - 1)`).
  That is every flush and FUA entry and every write between them; nothing
  was sampled. For example, `append` on ext4 at ef65025 is 630 flush or FUA
  points, 1,242 other writes and the last entry: 1,873.
- Workloads (README, "Workloads"): `append` (300 ticks of four 1,925-byte
  rows, a `sync` after each, finalize, join); `evict` (sealing every 40,
  evicting all but the newest 50 every 100 ticks); `rebase` (the rebase
  while writing with lowered thresholds, then 100 ticks and an eviction of
  all but 10 so the close rebases); `kill` (300 synced ticks, five queued
  without a sync, `SIGKILL`, then `Writer::open`, `resume_source` and 300
  more); `convert` (an in-place conversion of a v5 file written by dendro
  0.8.3 through `tools/old-format-helper`: 4 streams, 320 ticks sealed
  every 50, so 24 segments and 80 live rows).
- Positive control: `control` is `append` with each tick's mark written
  before the tick is handed to the writer, then 4 KiB appended and fsynced
  to another file in the directory, then `wal` and `sync`. The mark claims
  the tick before it is durable, and the side file's write puts entries
  between the mark and the tick's write, so the check must fail there.
- Second control, which breaks dendro rather than the marks:
  `control-nosync.patch` makes the v6 writer's `Media::sync`
  (`src/archive/v6/writer.rs`) return `Ok` without syncing, so no commit,
  seal or close in the writer issues an `fdatasync`. `submit.sh` applies it
  to the packed tree when `CR_PATCH=control-nosync.patch` is set. Run with
  `append` only. Prediction, written in the harness README (bb3a440)
  before the run: some points fail, because `sync` returns for ticks whose
  writes have not reached the device.
- Host: SystemsLab at https://iop-aws.systemslab.iop.systems, tag
  `ec2-c7i-xlarge` (c7i.xlarge, 4 vCPU), Debian GNU/Linux 13 (trixie),
  kernel `6.12.111+deb13-cloud-amd64`, device-mapper driver 4.48.0,
  `mke2fs 1.47.2`, `mkfs.xfs 6.13.0`. Mount options: ext4 `rw,relatime`;
  xfs `rw,relatime,attr2,inode64,logbufs=8,logbsize=32k,noquota`. The
  modules `dm-log-writes` and `dm-snapshot` loaded on the stock kernel; root
  and loop devices were available in the job, so nothing else was needed.
  One job per filesystem, each on its own host.

## Commits under test

- origin/main at dispatch: ef65025. The zeros-after-the-log change had not
  merged into it.
- That change's branch head, which moved during the work: a158a74 in the
  first full run, 1913b60 in the second (the second run's label says
  a158a74; `commit.txt` in its artifacts records 1913b60).
- The change as merged into origin/main: 4fb9615, run after review.

## Experiments

SystemsLab context `01a25d3b-9665-7077-28bb-66dbd9906ef6`.

| Experiment | Commit | Harness | What it was |
|---|---|---|---|
| 01a25d3b-97c1-71b7-69b5-c025069c9470 | ef65025 | ef7f0e8 | smoke, 30 ticks, 10 sampled entries; no control |
| 01a25d44-7c3e-7190-6173-76256abb1456 | ef65025 | 443ce0c | first full run; cancelled after the second superseded it |
| 01a25d44-8da1-7162-bb11-7895ff300bc0 | a158a74 | 443ce0c | first full run |
| 01a25d5a-61fc-712a-051c-1e298c455a9e | ef65025 | c83676e | second full run, every workload |
| 01a25d5a-6980-717a-38a8-23b9fd8b1e36 | 1913b60 | c83676e | second full run, every workload |
| 01a25d6d-b1dc-71d2-1c4b-225e1e5137da | ef65025 | 4fb4ef5 | the final control alone |
| 01a25d6d-bf75-71d0-af9f-b9f44eac734a | 1913b60 | 4fb4ef5 | the final control alone |
| 01a25e86-6e9b-71e8-3e76-cd607a0dea76 | 4fb9615 | bb3a440 | the merged zeros-after-the-log change, every workload |
| 01a25e86-7163-71e8-7f2d-5693eae83ae3 | 4fb9615 with `control-nosync.patch` | bb3a440 | the second control, `append` only |

The harness changed between runs (below, "Harness defects"). The results
below come from the second full runs, the final control runs, and the two
runs on 4fb9615.

## Results

### Measured

Points checked and points that failed, one run each (every entry after
`start` that is not a mark, plus the last entry). "fsck" is the count of
points where `e2fsck -fn` or `xfs_repair -n` exited non-zero.

| Workload | ext4, ef65025 | xfs, ef65025 | ext4, 1913b60 | xfs, 1913b60 | ext4, 4fb9615 | xfs, 4fb9615 |
|---|---|---|---|---|---|---|
| `append` | 1,873, 0 failed | 1,243, 0 failed | 677, 0 failed | 644, 0 failed | 678, 0 failed | 644, 0 failed |
| `evict` | 2,287, 0 failed | 1,298, 0 failed | 766, 0 failed | 691, 0 failed | 763, 0 failed | 691, 0 failed |
| `rebase` | 2,736, 0 failed | 1,761, 0 failed | 1,086, 0 failed | 947, 0 failed | 1,083, 0 failed | 947, 0 failed |
| `kill` | 4,626, 0 failed | 2,470, 0 failed | 1,310, 0 failed | 1,262, 0 failed | 1,314, 0 failed | 1,262, 0 failed |
| `convert` | 103, 0 failed | 53, 0 failed | 103, 0 failed | 53, 0 failed | 102, 0 failed | 53, 0 failed |
| `control` (positive) | 4,299, 3,919 failed | 2,145, 1,799 failed | 3,103, 2,414 failed | 1,546, 901 failed | 3,079, 2,399 failed | 1,546, 901 failed |
| fsck not clean, all workloads | 0 | 0 | 0 | 0 | 0 | 0 |

Of those points, the flush or FUA entries (`flush_points=` in each
`RESULT` line): `append` 630 / 623 / 328 / 321; `evict` 664 / 655 / 355 /
347; `rebase` 904 / 894 / 489 / 481; `kill` 1,248 / 1,237 / 639 / 630;
`convert` 36 / 31 / 38 / 31 (same column order). On 4fb9615 (ext4 /
xfs): `append` 328 / 321; `evict` 351 / 347; `rebase` 486 / 481; `kill`
639 / 630; `convert` 37 / 31; `control` 926 / 923.

4fb9615 is the zeros-after-the-log change as merged (#118). Since 1913b60
it changed `src/archive/v6/writer.rs` (the truncate's `max_len` from
`len_now()`, `punch_held` released only when `need > max_len`, a
short-write fault path) and `sys.rs::zero_allocated`, which now zeros per
block. On it, the `rebase` side channel shows the rename at ticks 100, 200
and 300 and at close on both filesystems, `kill`'s reopen returned
`last=Some(305)`, and `convert` sniffed v5 before and v6 after. Its whole
`append` log holds 20 FUA entries on ext4 and 18 on xfs, as on 1913b60.
Of its control's failing points, 2,389 and 897 report 4 acknowledged rows
missing and 10 and 4 report 0 streams (ext4, xfs).

From the first full run on a158a74 (01a25d44-8da1...), whose harness had
the eviction defect described below: `append` 679 and 644 points, `kill`
1,317 and 1,262, `convert` 101 and 53 (ext4, xfs), none failed.

Each failing point of the first control reports acknowledged rows missing
(or no streams yet, at the first tick) at a point after the tick's mark and
before its write. Outside the two controls, no check failed at any point.

The second control (`control-nosync.patch` on 4fb9615, `append`,
experiment 01a25e86-7163-71e8-7f2d-5693eae83ae3, harness bb3a440):

| | ext4 | xfs |
|---|---|---|
| log entries, of them marks | 615, 307 | 475, 307 |
| points | 49 | 29 |
| failed | 15 | 3 |
| fsck not clean | 0 | 0 |

- With no flush after the create, dm-log-writes logged every mark from
  `A1` to `J` before the tick data (Method: a plain write is logged at the
  next flush, a mark when sent). On ext4 the points before the marks
  (entries 262 to 277, the create, whose syncs do not go through
  `Media::sync`) passed; the points after `J` up to the flush+FUA at entry
  595 failed; the points from the unmount's FUA at entry 596 onwards
  passed. xfs has the same pattern: 142 to 147 passed, 451 to 453
  failed, 454 onwards passed.
- Every failing point, on both filesystems, reports "0 streams, expected 4"
  and "finalize returned but complete=None" (or `Some(false)`), before and
  after `ArchiveMut::open`. That is the stream-count check and the `complete`
  check. With no stream readable, the acknowledged-rows count has nothing
  to count, so it reports nothing. The first control fails the
  acknowledged-rows check, or the stream-count check at `A1`.

Other measurements from the second full runs (the 4fb9615 equivalents are
above):

- Every acknowledged tick was present at every point after its mark, in
  order, in all four streams, with the bytes written, before and after
  `ArchiveMut::open` (all `append`, `evict`, `rebase`, `kill` points above).
- No point held a tick more than one past the last acknowledged one
  (`append`, `evict`, `rebase`), or more than six (`kill`).
- `rebase` renamed a new file onto the path after each of the evictions at
  ticks 100, 200 and 300 and at the close, on both filesystems and both
  commits (the side channel's `FILE` lines: inode and birth time change at
  each).
- `kill`: the first process's five unsynced ticks (301 to 305) were all on
  disk when it died; the reopen's `resume_source` returned `last=Some(305)`
  on both filesystems and both commits.
- `convert`: the v5 file sniffed as v5 before and v6 after; at every point
  the fingerprint (every segment's bytes and every live row; 24 segments,
  1,200 segment rows, 80 live rows) equalled the input's, before and after
  `ArchiveMut::open`.
- The block pattern of one tick in steady state (`append`, tick 151, the
  entries between the marks `A150` and `A151`):
  - ef65025, ext4: four writes, a flush+FUA, a FUA; the tick is first
    readable at the last FUA.
  - ef65025, xfs: two writes, a flush+FUA, a FUA; readable at the last FUA.
  - 1913b60, ext4 and xfs: one write, one flush; the tick is readable at
    the write.
- FUA entries (with or without a flush) in the whole `append` log, mkfs
  and mount included (`RESULT crit=log`): ef65025 624 (ext4) and 622
  (xfs); 1913b60 20 and 18.

### Inferred

- On ef65025 every `fdatasync` of a tick commits the journal (ext4) or the
  log (xfs): the FUA entries are the commit records, and the tick is not
  readable until they are written. This rests on the entry kinds and
  where the tick first reads back, not on decoding the entries.
- On 1913b60, an overwrite of written zeros needs no metadata commit on
  either filesystem: a tick's `fdatasync` issues its data write and a
  flush, and the tick reads back after recovery at the write alone. This
  rests on the entry counts and the read-back at each point. I did not
  identify the remaining 20 and 18 FUA entries; mkfs and mount account for
  some, and `extend_past` (`src/archive/v6/writer.rs` at 1913b60), which
  writes zeros to the next chunk past the log when a record crosses the
  file's length, would need a metadata commit each time it runs.
- The writer thread commits a tick (write and `fdatasync`) when it receives
  it, without waiting for `sync`. Evidence: a control that marked the tick
  after `wal` and before `sync` failed at 12 and 1 of 3,097 and 1,546 points
  on 1913b60, because the tick's write and flush were often logged before
  the mark (experiment 01a25d5a-6980...).
- The FORMAT-v6 assumptions this covers on Linux, for these kernels and
  options, within the crash states the harness reaches (Limits): what
  `fdatasync` and `fsync` persist when every write up to a cut reaches the
  device whole (`append`, `kill`); the
  overwrite of written zeros (1913b60); punch and `Index` ordering
  (`evict`); rename onto the path and the directory sync, while writing and
  at close (`rebase`); the open's recovery of a killed writer's tail
  (`kill`); the conversion's rename (`convert`). `F_BARRIERFSYNC` is macOS
  only and is not covered.

## Findings

None in dendro within the crash states this harness reaches (Limits). No
point on any commit or filesystem failed a check other than the positive
controls'.

### Harness defects, found and fixed during the work

1. The eviction check required acknowledged ticks below an eviction's
   cutoff from the time the eviction returned (`E<cutoff>`). At points
   between the call and its return, the eviction had already committed and
   the rows below the cutoff were legitimately gone: 13 to 76 points per
   run failed in `evict` and `rebase` on both commits and filesystems in the
   first full runs, always at `last_mark=A100`, `A200`, `A300` or `E270`,
   always with the missing rows being exactly those of the segments below
   the pending cutoff. Fixed in c83676e: the workload marks `e<cutoff>`
   before the call, and the cutoff applies from that mark.
2. The control as first written (mark after `wal`, before `sync`) failed
   at 1,503 of 4,282 points on ext4 and 901 of 2,145 on xfs on ef65025 in
   the c83676e run, but almost nowhere on the zeros branch, because the
   writer commits a tick on receipt (Inferred, above). Moved to mark before
   `wal` with a side-file fsync in between, in 4fb4ef5; it then failed at
   901 to 3,919 points per run on both commits.
3. The first `rebase` workload did not rebase at close: the rebase while
   writing had just reset the punched bytes, so the close's condition (a
   quarter of the file punched, FORMAT-v6 §10.6) did not hold. c83676e
   restores the default thresholds before a last phase that punches enough.

## Limits

- What the harness reaches. A point is a prefix of the log, cut between
  whole entries. At a point every logged entry up to the cut has reached
  the device and none after it. Because of the logging order (Method),
  plain writes within one flush persist as a prefix in completion order,
  and FUA writes persist when they complete. Filesystem recovery runs on
  mount.
- What it does not reach:
  - a write torn inside one bio, at sector or 4 KiB granularity:
    dm-log-writes logs each bio whole;
  - a subset of one flush's writes that is not a prefix in completion
    order;
  - a device that drops a flush or acknowledges a write it has not
    persisted;
  - a kill in the middle of a write.
- On 1913b60 and on 4fb9615 a tick's commit and the previous tick's sync
  marker (FORMAT-v6, "Synced records") go out in one write. Measured: each
  of the 300 ticks in `append` is one write entry and one flush (for tick
  151, between `A150` and `A151`: entries 742 and 743 on ext4 and 604 and
  605 on xfs at 1913b60; 743 and 744 on ext4 and 604 and 605 on xfs at
  4fb9615). Inferred from the format: the marker has
  no sync of its own and the next commit follows it in the file, so the
  one write carries both. So a power loss that keeps a tick's commit and
  loses the sync marker before it cannot occur in this harness. The
  project's simulation and TLA+ model both found that power loss; this
  harness does not test it.
- A record torn across bios was not observed. Whether any point cut a
  record between two of its bios was not measured, because the log's entry
  sizes were not recorded.
- The positive control exercises one detection path. It plants the error
  in the marks, not in dendro, and every failing point reports either
  acknowledged rows missing (4 of them, one tick in four streams) or no
  streams yet, at the first tick. The second control breaks dendro
  itself, but its recording has no point between `A1` and `J`. Every
  failing point is one where no acknowledged tick is readable (0 streams).
  It does not show the harness catching one lost tick among durable ones
  in data dendro wrote.
- One kernel, one host class, default mkfs and mount options, buffered
  loop devices. One run per workload, commit and filesystem; the results
  are counts of points in one recording, not rates across recordings.
- `kill`'s first process died 20 ms after queuing its last ticks, and all
  five were written by then; a kill during a record's write is covered only
  by the prefix points, not by the kill itself.
- The v5 conversion's input is one shape (one source, four streams, Parquet
  segments from dendro 0.8.3).
