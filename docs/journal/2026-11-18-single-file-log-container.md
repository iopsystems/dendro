---
status: open
opened: 2026-11-18
updated: 2026-12-02
---

# One file in every state: an append-only log in place of SQLite

Status (2026-12-02): decided. The owner adopted the single-file container,
format v6, and rezolus 6.0.0 ships on it. A v6 build writes v6 only, and
converts a v4 or v5 archive to v6 automatically when it opens one. What
remains, in this order: finalizing the format specification
([docs/FORMAT-v6.md](../FORMAT-v6.md)), Gate 1 (resilience), then Gate 2
(performance and size). Both gates are under "Acceptance gates" below.

## Goal

Decide whether dendro's container should become one file in every state,
open, closed, crashed or being read, with no sidecar files. Today an archive
is one file only after a clean close. While it is open it also has `-wal` and
`-shm`, after a crash it has all three, and every write open leaves
`-lock` beside it (DESIGN.md, "How many files an archive is").

The owner wants one artifact in every state. SQLite cannot provide that with
any journal mode, so the question is whether a different container can, at
a cost the owner accepts. This entry is the GO/NO-GO probe. It writes no code
in `src/`.

## Why SQLite cannot be configured into one file

| SQLite mode | extra files while open | after a crash | readers while writing |
|---|---|---|---|
| WAL (today) | `-wal`, `-shm` | `-wal`, `-shm`; deleting `-wal` loses commits | yes; readers do not block the writer |
| WAL, `locking_mode=EXCLUSIVE` | `-wal` | `-wal` | no |
| rollback journal | `-journal` during each write (`DELETE`); a `-journal` that stays after the first write (`TRUNCATE`, `PERSIST`) | a hot `-journal`; deleting it corrupts the file | readers block commits |
| `journal_mode=OFF` or `MEMORY` | none | a kill mid-commit can corrupt the file | readers block commits |

Every mode either leaves a sidecar file beside the archive or loses one of
three properties FORMAT.md §1 relies on: a durable commit per append, a
valid file at every instant, and reads while the writer commits. This is SQLite's documented behaviour
(sqlite.org/wal.html, sqlite.org/lockingv3.html), not a dendro measurement.

The `-lock` file is a consequence of SQLite too. dendro cannot `flock` the
archive itself because SQLite's POSIX locks conflict with `flock` on macOS,
and on unix a `close()` of any descriptor on the archive drops every POSIX
lock the process holds on it (DESIGN.md, "One writing connection"). The
storage audit's finding 1 (2026-11-18-storage-audit.md) is that second
property: `sniff` closes a descriptor in the writer's process, SQLite's lock
is gone, and a refused `ArchiveMut::open` checkpoints and deletes a live
`-wal`. Reproduced in a scratch probe; committed rows were lost.

## The candidate

One file, written only by appending. Every commit is one record: a header
(kind, length), a payload, and a checksum over both, followed by
`fdatasync`.

- **Tick:** one record holding the tick's rows.
- **Seal:** one record holding the segment, its catalog entry, the
  clock observation, and the watermark that retires the WAL rows it covers.
  One record is one commit, so seal atomicity (audit invariant 3) is the
  record's checksum.
- **Recovery:** read forward to the last record whose checksum verifies. A
  torn tail is ignored by every reader and overwritten by the next writer.
  Nothing has to be repaired before a read.
- **Readers:** read up to the last valid record. No shared memory, so the
  one-host requirement (DESIGN.md cost 1) may relax for readers. Unchecked:
  whether a reader on NFS or SMB sees appends in order.
- **Lock:** the writer takes `flock` on the archive itself. With no POSIX
  locks on the file, nothing conflicts with it and no `close()` drops it.
  No `-lock` file.
- **Catalog:** periodic index records. Open seeks to the newest index record
  and scans the records after it.
- **Retention:** discussed under Criteria; this is the part most likely to
  fail.

### What it costs (given, not measured)

1. **Retention without `auto_vacuum`.** An append-only file does not return
   space on its own. The options are hole punching (`fallocate`
   `FALLOC_FL_PUNCH_HOLE` on Linux, `fcntl(F_PUNCHHOLE)` on APFS), a
   preallocated ring, or rewrite-and-rename. Rewrite-and-rename replaces the
   inode, so a reader following the live file loses it.
2. **Every in-place edit becomes an appended record.** Metadata patches,
   `bounds`, deleting WAL rows at a seal, compaction and documents all
   become records, and space comes back only through retention or a rewrite.
   The rules the audit checked (the watermark, `bounds`, `seq` order) must be
   rebuilt on the new container.
3. **No SQL catalog.** `src/archive/sqlite.rs` is 5,763 lines. The read
   paths, `verify`, copy, compaction, `open_bytes` (the browser reader) and
   rezolus's reader depend on it. This is a new format version with a
   copy-forward from v4 and v5, not an edit.
4. **A hole-punched file's apparent size grows without bound.** `st_size`
   keeps rising while allocated blocks stay bounded. A tool that copies
   without sparse support (`cp` on some platforms, an upload) copies the
   holes as zeros. A ring avoids this at the cost of a fixed preallocation.

## Decision Criteria

Written before the probe ran.

**G1, tick commit cost.** GO when, on each of APFS (macOS), ext4 and xfs
(Linux), the median per-tick time of `write` + `fdatasync` of one record is
no greater than the median per-tick time of today's tick commit on the same
input, over at least 15 interleaved trials per arm, beyond the difference
between the medians of two identical arms of today's commit (the A-vs-A
floor).

- Today's commit is SQLite at dendro's settings: WAL mode, `page_size=4096`,
  `synchronous=FULL`, `wal_autocheckpoint` of 4 MiB of pages, one
  transaction inserting a tick's rows into the v5 `wal` table, a PASSIVE
  checkpoint every 10 s.
- Input: DESIGN.md's mixed workload, 26 streams of 1,925-byte rows, one
  commit per tick.
- On macOS both arms use `fsync`, matching today's SQLite, which does not
  set `fullfsync` (audit finding 11). Both arms are also run with
  `F_FULLFSYNC` and reported, not used for the verdict.
- Prediction: the log arm is faster, because SQLite's commit writes 3.14x
  the row payload to `-wal` (DESIGN.md, "What a row costs to write") and the
  log writes about 1.0x. A log arm no faster than SQLite beyond the floor
  refutes that the write volume is what costs time per commit; the criterion
  then turns on the fsync alone.

**G2, bounded retention by hole punching.** GO when, on each of APFS, ext4
and xfs, a rolling buffer keeps its allocated size bounded:

- Append records of the G1 workload plus a 4 MiB seal record every 1,000
  ticks. Hold a working set of 256 MiB: once the live span passes it, punch
  the oldest records' whole filesystem blocks.
- Run until 20x the working set (5 GiB) has been appended.
- Bounded means allocated bytes (`st_blocks` x 512) at the end are at most
  1.10x the live bytes plus one filesystem block per punched region
  boundary, and allocated bytes at 10x and 20x differ by at most 2%.
- Report also: the extent count at the end (`filefrag` on Linux), and the
  median and p99 time of one punch call.
- A reader opened at the start and following the file must read every
  record that was live when it read it, and must see zeros, never another
  record's bytes, where a punch landed.

**NO-GO** if any of the three filesystems cannot keep the bound by hole
punching, so that retention would need rewrite-and-rename. Reopen if a ring
layout is designed whose fixed preallocation the owner accepts.

**Not decided by this probe:** read throughput against today's catalog
queries, the open time of a large archive (index records), compaction, how
readers behave on network filesystems, and Windows. A GO here means the
format is worth designing, not that it ships.

## Scope

In: the container's file layout, commit, recovery, locking and retention.

Out: the encoder, the segment encoding (its own entry,
[2026-11-19-segment-encoding.md](2026-11-19-segment-encoding.md)), and the
replication wire.

As first written, this also put the audit's other findings out of scope.
It said findings 1 (lock ordering) and 4 (no `journal_size_limit`) need
fixing on the current format whatever this probe decides. On 2026-11-19 the
owner chose instead to fix no audit finding on the current format and to
carry them all here; see "Requirements carried from the audit".

## Plan

1. A standalone probe crate, outside the crate's workspace: the SQLite arm
   is dendro's own writer connection, and the log arm is `write` +
   `fdatasync`. Its source is in
   [2026-11-18-single-file-log-container/](2026-11-18-single-file-log-container/),
   with the patch it needs and the commands that build and run it.
2. G1 on macOS APFS, then in a Linux VM on the rack on ext4 and xfs.
3. G2 on the same three filesystems.
4. Record the numbers, the commands and the verdict here.

## Evidence

### The probe

A standalone crate in
[2026-11-18-single-file-log-container/](2026-11-18-single-file-log-container/),
outside the workspace. It depends on dendro at a7000b5 with
one scratch patch: `ArchiveMut::open_for_write` made `pub`, and a
`probe_pragma` method added so the SQLite arm can set `fullfsync`. The
SQLite arm is therefore the writer thread's own connection and its own
`insert_wal_rows_batch`, not a re-implementation.

- **G1:** each trial runs every arm on a fresh file: 200 warm-up ticks, then
  1,000 timed ticks. A tick is 26 rows of 1,925 bytes from a fixed seed. The
  arms rotate their start position each trial. Arms: `sqlite_a`, `sqlite_b`
  (identical; their difference is the floor), `log_a`, `log_b`, and on
  macOS `sqlite_full` and `log_full` with `F_FULLFSYNC`. The log arm's time
  includes encoding the record and its CRC32, and also generating the
  tick's rows, which the SQLite arm does before its timer starts; that
  biases against the log arm. The SQLite arm's time includes binding. The figure per arm is the median over trials of each trial's
  median per-tick time.
- **G2:** one writer appends ticks and a 4 MiB seal record every 1,000
  ticks, each followed by `fsync` (`fdatasync` on Linux). Once a live span
  exceeds 256 MiB it drops the oldest records and punches whole blocks below
  the new live start, in punches of at least 1 MiB. A reader thread follows
  the file from the start, sleeps 4 s every 20,000 records so punches land
  under it, and checks each record's bytes against a regeneration from its
  sequence number. A byte that differs is allowed only if it is zero and
  below the punch frontier; anything else counts as a violation.
- **The violation check was verified by mutation:** with `PROBE_CORRUPT`
  set, the writer overwrites 16 bytes of a live record 1,000 records back.
  The reader reported `VIOLATIONS 1` at that record's offset.

### macOS (APFS), Apple M4 Max, macOS 26.6.2

Measured, 15 trials, per-tick microseconds:

| arm | median of trial medians | range of trial medians | median p99 |
|---|---|---|---|
| `sqlite_a` | 222.8 | 205.7–287.0 | 3,487.0 |
| `sqlite_b` | 220.3 | 204.4–317.5 | 3,384.8 |
| `log_a` | 71.2 | 67.8–85.7 | 100.0 |
| `log_b` | 71.7 | 66.9–88.1 | 105.0 |
| `sqlite_full` | 4,254.3 | 4,214.2–4,325.1 | 17,304.3 |
| `log_full` | 4,236.9 | 4,199.5–4,300.7 | 6,798.9 |

- **G1 holds on APFS.** The A-vs-A floor is 2.5 us (222.8 against 220.3).
  The log arm is 151 us faster per tick, a factor of 3.1, and the trial
  ranges do not overlap.
- **The prediction held.** The probe did not count bytes written, so this
  does not show that write volume is the cause.
- **`F_FULLFSYNC` erases the median difference.** Both arms take about
  4.25 ms, so the cache flush is the whole cost. The log arm's p99 is 2.5x
  lower (6.8 ms against 17.3 ms). The SQLite tail is probably the commits
  that run a 4 MiB autocheckpoint; the probe did not attribute it.
- **G2 holds on APFS.** Allocated bytes over live bytes are 1.0370 at 10x
  (2,560 MiB appended) and 1.0361 at 20x (5,120 MiB), well under 1.10x, and
  differ by 0.09%. The apparent size grows with the bytes appended (5,120
  MiB at the end), as cost 4 says.
- 4,172 punches took a median of 27 us and a p99 of 1,528 us.
- The reader read 24,868 records whole and 72,742 fully punched, one partly
  punched, and 0 violations.

### Linux (ext4, xfs)

The first run put both filesystems in one job and timed out at 5,400 s
during xfs G2. The upload steps never ran, so it produced no numbers. Rerun
as one job per filesystem with a 10,800 s limit.

Setup: Debian 13 guests (`debian-13-6.12`, image build 20261113.1, kernel
6.12.116), 24 vCPU, with ext4 on hv02, a Zen 1 host (systemslab experiment
01a1f2f4-4e26-7196-55d9-9debff780f2f) and xfs on hv01, a Zen 2 host (experiment
01a1f2f4-4eba-719a-0fb7-79f7b0be970d). Each filesystem is made fresh on a
24 GiB loop device (`--direct-io=on`), backed by a file on the guest's ext4
root disk `vda`, which reports `write back`. A guest `fdatasync` therefore
goes through the loop device and virtio to the host's storage. Each tick
takes 15.5 to 18.8 ms on this stack, about 73 to 84 times the Mac's SQLite
arm and 219 to 253 times its log arm; the probe did not time `fdatasync`
separately. The time follows the host rather than the filesystem: the
SQLite arm took 18.7 and 18.8 ms on hv02 and 16.2 and 16.6 ms on hv01,
counting the follow-up runs below, which swap the hosts. The absolute times describe
this stack, not bare-metal disks; the comparison between arms holds because
both arms ran on the same stack, interleaved.

Measured, 15 trials, per-tick microseconds, median of trial medians:

| arm | ext4 | ext4 trial range | xfs | xfs trial range |
|---|---|---|---|---|
| `sqlite_a` | 18,704.0 | 9,474.8–19,003.2 | 16,216.1 | 6,553.5–16,321.8 |
| `sqlite_b` | 18,724.4 | 9,543.3–19,022.5 | 16,257.2 | 6,404.3–16,322.0 |
| `log_a` | 18,027.5 | 7,950.1–18,245.7 | 15,565.3 | 4,831.5–15,674.2 |
| `log_b` | 18,024.3 | 7,629.7–18,210.4 | 15,536.5 | 4,902.6–15,629.6 |

- **G1 holds on ext4 and xfs.** On ext4 the log is 677 us faster (3.6%)
  against a floor of 20 us. On xfs it is 651 us faster (4.0%) against a
  floor of 41 us.
- **The sync probably dominates on this stack,** inferred from the small
  relative difference; it was not timed. The absolute saving is about 4x
  the Mac's 151 us. I don't know why; the probe did not measure where
  inside the commit the time goes.
- **The first trials of each job ran fast.** Trial 0 of each job, and on
  xfs the first two arms of trial 1, ran at 31% to 54% of the others'
  per-tick time, in every arm that ran in that window: about the first 45 s
  of the job. I don't know why. The trial ranges in the table include them.

G2, allocated over live bytes:

| appended | ext4 | xfs |
|---|---|---|
| 2,560 MiB (10x) | 1.0010 | 1.3300 |
| 5,120 MiB (20x) | 1.0002 | 2.9884 |
| range over the run | 1.0000–1.0038 | 1.0931–2.9884 |

- **G2 holds on ext4.** Punches took a median of 233 us and a p99 of
  957 us.
- **G2 fails on xfs as written.** Allocated bytes swing between 275.8 and
  765.0 MiB against 256 MiB live, and the excess does not trend with bytes
  appended. Punches took a median of 133 us and a p99 of 473 us.
- **Extent counts were not collected.** The criterion asked for them, but
  `filefrag` produced no output in any Linux job, and the probe discards a
  failed command silently.
- **The Linux reader checks prove nothing.** With 16 to 20 ms per record (G2
  wall time over records written), the writer never got 256 MiB ahead of
  the reader. The reader read all 97,611
  records whole and none punched, so the punched-region check never ran.

### Follow-up: what xfs's excess is (prediction written before running)

Hypothesis: the excess is xfs speculative preallocation past end-of-file,
which xfs sizes in proportion to the file's size. It is not
punched-but-retained space.

- Prediction: with the file kept, the blocks `xfs_bmap` reports beyond EOF
  roughly equal allocated minus live; mounted with `allocsize=64k`, which
  fixes the preallocation size, the ratio stays under 1.10x at 10x and 20x.
- Refutation: under `allocsize=64k` the ratio still exceeds 1.10x, or the
  excess lies below EOF. That would mean xfs does not free the punched
  ranges, which is the NO-GO case.
- In the same job, ext4 and xfs are rerun with `--no-sync`. The writer then
  outruns the reader, so the punched-region check runs on Linux.

Result: hv02, experiment 01a1f329-da5c-71bb-cfe1-b0e8dbae7313, same image
and loop setup.

- **A, xfs default mount, sync, 10x, file kept.** While the file was open,
  the ratio swung between 1.22x and 3.00x, ending at 1.75x, as before.
  After close, the file holds 268,677,120 allocated bytes against
  268,420,552 live, 1.0010x. `xfs_bmap` shows one hole followed by one
  256.2 MiB extent, and nothing past EOF. A sync and a cache drop changed
  nothing.
- **What A did not show.** `xfs_bmap` ran after close, so it never saw the
  extent past EOF while the file was open. That the excess was post-EOF
  preallocation is inferred from close releasing it and from B.
- **B, xfs `allocsize=64k`, sync, 20x.** The ratio is 1.0012 at 10x and
  1.0003 at 20x, with a range of 1.0000 to 1.0039 over the run. That is the
  same curve as ext4. The prediction held: fixing the preallocation size
  removes the excess, so xfs does free the punched ranges.
- **C, ext4, no sync, 10x.** The reader read 24,872 records whole and
  23,973 fully punched, one partly punched, and 0 violations.
- **D, xfs default, no sync, 10x.** The reader read 24,872 records whole and
  23,973 fully punched, one partly punched, and 0 violations. Punches took a
  median of 1,278 us and a p99 of 3,431 us, about 10x their cost with sync.

## Verdict on the criteria

| | APFS | ext4 | xfs |
|---|---|---|---|
| G1, tick commit | GO, 3.1x faster | GO, 3.6% faster | GO, 4.0% faster |
| G2 as written | GO | GO | fails at the default mount: up to 3.0x while open |
| G2, `allocsize=64k` | | | GO |
| G2, 16 MiB chunks, set by the writer | GO, 1.0625 | GO, 1.0625 | GO, 1.0625 |
| G2, extent size hint, set by the writer | | | GO, 1.0039 |
| reader sees only its bytes or zeros | yes | yes | yes |

- **G1 passes everywhere.** The log never costs more per tick than today's
  commit. Where `fsync` is cheap (APFS) it is 3.1x faster; where `fsync`
  dominates (this VM stack) the difference is a few percent.
- **Hole punching frees space on all three filesystems.** The NO-GO
  condition, retention that needs rewrite-and-rename, is not met.
- **G2 as written fails on default-mounted xfs.** While the file is open,
  xfs holds up to 2x the working set beyond the live data, and releases it
  at close. That this is speculative preallocation past EOF is inferred
  from A, B and the hint run below, not observed. A mount option fixes it,
  but dendro cannot require a mount option of its users.
- **Open question for the owner, after the first xfs run.** Either accept a
  transient overshoot of up to 3x on xfs, or have the writer control
  preallocation for its own file. The follow-up below tested two per-file
  controls, and both hold G2 on xfs.

Status stays `open`: the probe finished, and the decision to design the
format is the owner's.

### Follow-up: the writer controls its own preallocation

The owner's direction (2026-11-19): find out whether xfs has an extent size
hint that works; otherwise preallocate in fixed chunks, which the owner
thought probably good for several reasons.

Two variants, written before running:

- **Extent size hint (xfs only).** `FS_IOC_FSSETXATTR` with
  `FS_XFLAG_EXTSIZE` and `fsx_extsize` = 1 MiB, set on the empty file and
  read back. Expectation, from memory of xfs's buffered-write path and not
  checked: xfs does not use delayed allocation for a file with a hint, so no
  speculative preallocation happens.
- **Chunked preallocation (all three).** Before each append, if the record
  would cross the allocated end, allocate the next 16 MiB without moving
  EOF: `fallocate(FALLOC_FL_KEEP_SIZE)` on Linux, and
  `fcntl(F_PREALLOCATE, F_ALLOCATEALL, F_PEOFPOSMODE)` on macOS. `O_APPEND`
  still appends after the last record.
- **Bound:** allocated bytes stay below live + 16 MiB (the chunk) + 1 MiB
  (the punch granularity) + one filesystem block: about 1.067x at a 256 MiB
  working set. (As first written this added one record and stated 1.07x;
  with a 4 MiB seal record that sum is 1.082x, and the term is not needed,
  because allocation runs before each write.)
- **Prediction, xfs:** both variants hold G2. The hint gives about 1.00x
  and chunks at most 1.07x, steady from 10x to 20x. A hint run that
  overshoots like the default mount refutes the expectation.
- **Prediction, G1:** neither variant costs more per tick than the plain
  log beyond the floor. A preallocated extent is unwritten, and converting
  it on first write is a metadata change that `fdatasync` must persist, as
  is the size change it saves, so I expect no difference. A slower
  preallocated arm refutes that.
- **Smoke run on APFS (one run, 2 trials, 64 MiB working set, not
  evidence):** chunks held allocated bytes at live + 16 MiB (80.0 to 80.9
  MiB against 64), and the preallocated arm ran 52.9 us per tick against
  63.1 us.

Result:

- **Where it ran.** xfs on hv02 (experiment
  01a1f4e7-0dea-7144-4c9d-1f5547dfbcbc) and ext4 on hv01 (experiment
  01a1f4e7-0e6f-71ff-49ae-62344ed60831). The hosts are swapped from the
  first runs; the same image and loop setup.
- **The hint was set.** It read back as `xflags 0x80000800`, `extsize
  1048576`.

G2, allocated over live bytes, measured:

| variant | 10x | 20x | range over the run |
|---|---|---|---|
| xfs, extent size hint 1 MiB | 1.0048 | 1.0039 | 1.0010–1.0075 |
| xfs, 16 MiB chunks | 1.0634 | 1.0625 | 1.0479–1.0661 |
| ext4, 16 MiB chunks | 1.0634 | 1.0625 | 1.0479–1.0661 |
| APFS, 16 MiB chunks | 1.0634 | 1.0625 | 1.0479–1.0661 |

- **Both variants hold G2, and the prediction held.** The hint's run matches
  `allocsize=64k`.
- **The chunked runs are identical on all three filesystems.** Every row
  reads live + 16 MiB plus up to one 1 MiB punch, because a filesystem then
  allocates exactly what the writer asks for.
- **Readers.** The APFS reader read 72,742 records fully punched and 0
  violations. As before, the synced Linux readers never fell behind into a
  punched range.

G1, per-tick microseconds, median of 15 trial medians:

| arm | APFS | ext4 | xfs |
|---|---|---|---|
| `sqlite_a` | 216.4 | 16,561.0 | 18,791.5 |
| `log_a` | 65.4 | 15,987.8 | 18,030.3 |
| `log_b` | 66.6 | 15,996.8 | 18,063.4 |
| `log_prealloc` | 51.0 | 15,908.0 | 17,995.8 |
| `log_extsize` | | | 17,989.3 |
| floor (`log_a` against `log_b`) | 1.2 | 9.0 | 33.1 |

- **The prediction failed in the favourable direction.** Preallocation
  costs nothing per tick anywhere.
  - On APFS it is 22% faster than the plain log (51.0 against 65.4 us).
  - On ext4 it is 80 us (0.5%) faster, against a 9 us floor.
  - On xfs the preallocated arm is 35 us faster than `log_a` and the hint
    arm 41 us, against a 33 us floor: just outside it, and under 0.25%.
- **Why APFS gains, not shown.** Probably the `fsync` after an append that
  stays inside allocated space does not have to persist an allocation; the
  probe did not trace it.
- **The fast first trials did not recur.** Every Linux arm's range is now
  within 4% of its median. This G1 ran after 27 (ext4) to 60 (xfs) minutes
  of G2, so it never ran in a job's first 45 s; that is probably why
  (inferred).

Both mechanisms work on xfs. Chunks work on all three filesystems, bound
the allocation at the working set plus one chunk whatever the filesystem
would do by itself, and cost nothing per tick. Which one the design uses, and whether xfs
also gets the hint, is the owner's choice and is not yet made. (Decided
2026-11-19: chunks, no hint; see "Decisions and open items".)

## Decisions and open items

- **v6 adopted (owner, 2026-12-02).** dendro adopts the single-file
  container (format v6), and rezolus 6.0.0 ships on it.
  - A v6 build writes v6 only. No path creates or appends to a SQLite (v4
    or v5) archive (FORMAT-v6 §14.1).
  - A v4 or v5 archive is converted to v6 automatically when it is opened,
    as rezolus converts a `.rez` recording today. Reading v4 and v5 exists
    only for that copy-forward (FORMAT-v6 §14.3, which says where the copy
    goes).
  - The order of work: finalize the specification; prove v6 resilient under
    every condition where v5 failed (Gate 1); then prove performance and
    size (Gate 2).
  - The narrowed `immutable=1` rules for the copy-forward's SQLite read, and
    their costs, are confirmed (FORMAT-v6 §14.2).

  This replaces the earlier plan, in this entry's design and in the draft,
  under which a v6 build kept reading and writing v4 and v5 in place through
  the 6.x line. The W, R, Q and S criteria no longer decide between v6 and
  v5; they are acceptance thresholds (Gate 2). The fixed-v5 entry
  (`docs/journal/2026-12-02-fixed-v5-reject-arm.md`, in review, not yet on
  main) argued that the v5 write path stays under either decision; under
  this decision it does not, because a v6 build has no v5 write path.

- **Conversion details (tech lead, 2026-12-03), from the review of the
  specification:**
  - `Archive::open` caches its conversions within a process (at most four,
    keyed on the source's inode and the sizes, mtimes and ctimes of the file and its
    sidecars; FORMAT-v6 §14.3). metriken-storage reopens an archive per
    table and per lazy catalog read, so without the cache a viewer would
    copy a v5 recording many times per session. A cache that crosses
    processes was not chosen: it needs a shared fill rule and a place on
    disk that every reader can write.
  - An in-place conversion refuses a file with more than one hard link.
    Converting one name left the other names on an unstamped v5 file that
    two older writers could write at once, losing commits; refusing costs a
    caller with hard links one `rewrite::copy_forward`.
  - Gate 1 gains row C3 (a pre-0.8.0 rollback-journal `Writer` across a
    conversion) and conversion cases for the cache, the hard-link refusal
    and a process-wide registry of conversions in progress, and the probe
    gains a torn-write kill mode, without which row L2 could not fail.
    Finding 12 gets no row: `Archive::open` holds its read-only connection
    while it opens the finished-read handle, so that handle's failed close
    cannot checkpoint (FORMAT-v6 §14.2).
  - v5's write-path findings are not fixed on `main`, which is the v6 line;
    the fixed-v5 entry's Outcome records this.
- **Preallocation (owner, 2026-11-19).** The writer preallocates its file
  in fixed chunks on every filesystem, and sets no xfs extent size hint.
  The owner's reason: chunks alone keep the behaviour "consistent
  regardless of filesystem". The space bound is then the working set plus
  one chunk on any filesystem: measured at 1.0625x at 20x on APFS, ext4
  and xfs, and at most 1.0661x over the run.
- **Open: a filesystem without `fallocate`.** A filesystem that refuses
  `fallocate` (`EOPNOTSUPP`) needs a fallback. Such a filesystem may refuse
  hole punching too (NFS before 4.2 has neither operation; stated from
  knowledge, not checked here). Retention there would then need
  rewrite-and-rename, or dendro refuses the filesystem. The probe tested
  neither.
- **Proposed, not yet confirmed by the owner: segment payloads are opaque
  to the container.** A record would carry the segment's bytes and the
  catalog fields the encoder reports (rows, first and last timestamps). The
  encoding inside is its own entry,
  [2026-11-19-segment-encoding.md](2026-11-19-segment-encoding.md).

## Requirements carried from the audit

On 2026-11-19 the owner chose not to fix the storage audit's findings
(2026-11-18-storage-audit.md) on the SQLite format, and to carry each one
here as a requirement. Each requirement needs a test in the new format that
fails if it is broken.

Container-level findings, each a property the new container must hold:

| Audit finding | Requirement on the new format |
|---|---|
| 1: a refused open deletes a live `-wal` | A refused open writes nothing, and no `close()` in the writer's process releases the writer's lock. The `flock` is on the archive file itself. |
| 2: the `immutable=1` fallback reads pages rewritten under it | A reader never assumes the file is unchanging unless the writer says it is finished. Every record a reader uses is checked against a checksum. A v6 read open has no `immutable=1` mode to fall back to (FORMAT-v6 §8.2). A v6 build reads a v4 or v5 file only to copy it forward on open (FORMAT-v6 §14.3), and an older build may still write that file, so the copy-forward's SQLite read falls back to `immutable=1` only when neither a `-wal` nor a `-journal` exists beside the archive's symlink-resolved path and the filesystem reports `ST_RDONLY`, and an `immutable=1` handle holds a shared lock on an existing `-lock` file beside that path until the copy has read the source; the in-place conversion refuses a source with a live writer (FORMAT-v6 §14.2, §14.3, which name the cases left open). |
| 3: copies are not in WAL mode | A copy is the same format as its source, with no mode to reset. |
| 4: `-wal` keeps its high-water size | Space is bounded by retention and the preallocation chunk (measured above); no sidecar exists. |
| 10: a kill during create leaves an unopenable file | Create is atomic: a file either has a valid header record or does not exist under its name (write and sync under a temporary name, then rename without replacing an existing file: `renameat2(RENAME_NOREPLACE)` on Linux, `renamex_np(RENAME_EXCL)` on macOS; then sync the directory). |
| 11: no `fullfsync` on macOS | Decide and document what a commit's sync means on macOS. In the probe a log-arm tick took 4.24 ms with `F_FULLFSYNC`, against 71 us with plain `fsync`. |
| 12: checkpoint-on-close enabled late | No connection has close-time side effects. |
| 14: `seq` wraps through `as i64` | Sequence numbers are checked on every conversion. |
| 17: retention reads one page per segment | Retention reads catalog fields only, never segment payloads. |
| 18: catalog reads are not index-only | Catalog queries read catalog fields only. |

Requirements 2, 17 and 18 conflict under the candidate as written. A seal
record has one checksum over its catalog entry and its payload, so a reader
cannot verify the catalog fields of the seal records after the newest
index record without reading their payloads. The design has to give the
catalog fields their own checksum within the record, or accept reading
those trailing seal records in full.

Writer-logic findings, which a new container does not fix by itself:

| Audit finding | Requirement on the new writer |
|---|---|
| 5: dropped ticks reported as `Ok`, uncounted | Dropped ticks are counted and readable. The consecutive count resets only on a tick commit. |
| 6: a caller closure's panic kills the writer silently | A panic in caller code becomes the writer's reported error. |
| 7: a stream named twice in a seal batch stops the writer | A seal batch names each stream once (deduplicated or refused). |
| 8: add and resume are several commits | Adding and resuming a source are one record each. |
| 9: a seal that keeps failing is never surfaced | Deferred seals are counted per stream. |
| 13: a tick's fallback loses cross-source atomicity, and its warning names the wrong cause | A tick is one record, so it is atomic across sources; there is no per-source fallback. A tick naming an unknown source is refused whole, with an error that names the source. |

Two design questions are decided in the new format's design, not here:
finding 15 (a seal deletes an encoder's dropped leading run) and finding 16
(`clock_offsets` holds caller pairs). The audit's docs items d1–d13 describe
the SQLite format and are replaced with the new FORMAT.md.

## Design (2026-12-02)

The owner's decision (2026-12-01): settle the single-file container before
rezolus 6.0.0 is tagged, judged on whether it is fast enough to write, read
and query, and on space. rezolus 6.0 reads schemas 4 and 5, and its
readiness entry (`docs/journal/2026-10-08-6-0-release-readiness.md` in the
rezolus repository, decision 8) plans no change to the `.dendro` layout after
6.0.0. Its decision 18 (2026-12-01) holds the 6.0.0 tag until this
container is adopted or rejected, and its GO criteria also require storage
audit finding 2 to be removed or fixed before 6.0.0 (see Gate 1 row F2
below). A schema 6 shipped in a later 6.x would make 6.0 readers, systemslab's
pinned one included, refuse new archives. So 6.0 ships v6 or does not ship
it at all. On 2026-12-02 the owner decided that it ships v6 (see "Decisions
and open items").

The specification is a draft format document,
[docs/FORMAT-v6.md](../FORMAT-v6.md). It covers record framing and kinds, the
two checksums, the index record and how open finds it, every v5 in-place
operation as a record or a rewrite (its §6 table), durability, locking,
create, space, copies, reading, `open_bytes`, the replication wire, the
migration, and each audit requirement with its test (its §15).

Decisions it records, beyond the owner's (16 MiB chunked preallocation, no
xfs hint, hole punching, every audit finding carried here):

- **Two checksums per record.** One CRC32C covers the head and the
  structured fields, and each blob (a segment, a row, a document body)
  carries its own CRC32C. Catalog fields are then verified without reading
  payloads, which resolves the conflict between requirements 2, 17 and 18
  recorded above.
- **Open finds the catalog from the end.** Every record names the newest
  index record before it; a reader reads the tail, follows that offset,
  and reads forward from the index. An index is written at least every
  max(16 MiB, 4 × its own size) of records or 4,096 records, and when 4 MiB
  of whole filesystem blocks are waiting for an index before they can be
  punched, unless the writing handle has had a punch refused (FORMAT-v6
  §4.3, `punchable_bytes`).
- **A commit is a list of operations in one record**, so every v5
  transaction (tick, seal, add, resume, retention, compaction, a copy)
  stays atomic. A seal retires its WAL rows by raising a per-stream floor,
  not by a delete. Seals and retirements only raise the floor; it is not
  recomputed from the segments that remain, because v5's `MAX(last_ts)` over
  existing segments would un-shadow covered rows if retention dropped a
  stream's every segment while their bytes were still in the file. v5
  lowers a watermark on three paths: replication `Sync` and deleting a
  stream's newest segment map to an explicit `ResetStream`; retention
  evicting a stream's newest segments does not lower v6's floor, and v5
  deletes the covered rows first, so the visible rows are the same.
  `SegmentAfter` and `prune_wal` change rows without lowering it; `prune_wal`
  maps to a bounded `RetireRows`.
- **Identities stay strings.** A source's `uuid` and `origin` and a
  document revision's `uuid` are stored as strings, as v5's `TEXT` columns
  are, because `add_source_with_uuid` accepts any string.
- **An older build reads a newer v6 file but does not write it.** Readers
  skip an unknown record kind, operation or index section unless its high
  bit says they must understand it. A writer refuses any file holding
  something it does not know, because it rewrites state into index records,
  punches and rebases, and would drop what it skipped.
- **A writer checks it locked the file at the path.** A rebase renames a new
  file over the old, so a writer that opened the old file before the rename
  compares device and inode with the path after taking its lock.
- **Dead records are punched.** A tick record dies when its slowest stream
  seals past it, so the live file holds about the last `max_age` (300 s) of
  ticks for every stream, where v5 holds each stream's unsealed rows only.
  Criterion S2 bounds the difference. For callers that never seal some
  streams, the writer carries those streams' live rows forward so old
  records can die.
- **A finished archive is rewritten dense when it closes, if that fits.**
  A rebase writes a new file and renames it over the old one, leaving a
  `Superseded` record in the old one. The owner accepted that a punched
  file's apparent size grows (cost 4). But the rezolus viewer uploads whole
  files, and `open_bytes` takes a buffer of the apparent size, so a finished
  recording should have no holes. The rebase runs at close when dead and
  punched bytes are at least 25% of the apparent size, under a 5 s deadline;
  a rebase that does not finish by then is abandoned, the archive is left as
  it was and keeps its holes until a rebase on request. Criterion W3 measures the copy rate, and so how large an
  archive this covers.
- **macOS commits use `F_BARRIERFSYNC`**, with `F_FULLFSYNC` at close,
  finalize and every 10 s (finding 11). This is the draft's proposal for the
  owner to confirm. A commit then survives a kill and a panic, and a power
  loss loses at most 10 s of commits and never reorders them.
- **Filesystems without `fallocate`** (the open item above): the writer
  appends without preallocating; where punching is refused, retention is by
  rebase. Writers on NFS, SMB/CIFS and 9P are refused; on NFS, Linux
  emulates `flock` with POSIX locks, so finding 1's mechanism returns, and
  the other two were not checked and are refused with it. Readers there are allowed and
  rely on the checksums. Windows takes a byte-range lock past the end of the
  file and uses the rebase fallback. Neither is measured.
- **Migration (owner, 2026-12-02).** A v6 build writes only v6, and opening
  a v4 or v5 file copies it forward. A writing open (`ArchiveMut::open`,
  `Writer::open`) converts the file in place: it refuses a source with a
  live writer (FORMAT-v6 §14.3 names the exceptions), writes the copy under
  a temporary name, compares it with the source and renames it over the
  file. A read-only `Archive::open` copies into an unlinked temporary file
  and adds no row to the input.
  Removing v4 and v5 reading is a separate decision, no earlier than
  rezolus 7.0 (FORMAT-v6 §14).
- **The replication wire does not change.** Frames carry rows and segments,
  which are the same values in v6. Two passages of WIRE.md name SQLite
  (§2.1's value limit, which v6 keeps, and §3's reason for `i64`); both
  change in wording only.

Which decisions are the owner's and which are the draft's is marked in the
document. The draft's choices that Gate 2's results depend on are the
macOS sync (W1), the rebase at close (W3, S1), the index cadence (R2, S2) and
the punch threshold (S2, S3).

## Acceptance gates (2026-12-02)

Written 2026-12-02, before anything is measured. First written the same day
as GO/NO-GO criteria for choosing between v6 and v5, and revised after a
design review. After the owner adopted v6 (see "Decisions and open items"),
they were split into two gates, run in order. Gate 1 asks whether v6 holds
under every condition where v5 failed. Gate 2 asks whether v6 is meaningfully
worse than v5 at writing, reading, querying or space. Gate 2's measurements
count only once Gate 1 has passed.

### Gate 1: resilience

Each row below is a condition under which v5 failed, a failure case the
fixed-v5 entry (`docs/journal/2026-12-02-fixed-v5-reject-arm.md`, section 2)
ran on Linux, or a hazard of the conversion that has no v5 counterpart.
They are storage-audit findings 1 to 10, 13 and 14, then SIGKILL during a seal, an index, a punch and a
rebase, SIGKILL during create, an injected `EIO` once and persistently, and
two real user accounts, then the conversion hazards FORMAT-v6 §14.3
describes. Findings 11 and 12 are not rows; see after the table. Gate 1 passes when
every row passes on every platform the row names.

Each test must fail when its requirement is broken. Each row names the
mutation that turns it red. A test counts only after it has been run once
with that mutation and seen to fail, then without it and seen to pass. A
row's v5 result, where the audit or the fixed-v5 entry has one, is in its
first column.

**The harness.** The fixed-v5 entry's crash probe
(`docs/journal/2026-12-02-fixed-v5-reject-arm/crashprobe/`), in two parts:

- `faultshim.c`, an `LD_PRELOAD` library. It counts the writes, syncs and
  truncates (`fallocate` included) a process makes on the archive's files.
  At call N it sends the process `SIGKILL` before the call runs, or fails
  the call with `EIO`.
- A driver that uses only dendro's public `Writer` and `Archive` API. It
  runs one fresh process per fault point, and after each one checks the
  archive: a read-only open and `verify(Quick)`; the recovery open; every
  row read back and compared with the ticks the child acknowledged (a tick
  is acknowledged when `sync` returned `Ok` after it was queued); live rows
  that a segment covers (a half-applied seal); `verify(Full)`; and a next
  writer that opens, adds a source, appends and joins. A point passes when
  no acknowledged tick is missing, no row is duplicated or wrong, every
  check is clean, and the next writer works.

The same harness runs against v5 and v6. It is built against the measurement
branch (Gate 2, "Arms in one binary"), whose test-only switch at create
picks the format: `DENDRO_FORMAT=5` is v5 at fd5f378, `6` is v6. The v5 runs
repeat the fixed-v5 entry's results and show which rows v5 fails.

Changes the probe needs, made before any v6 run:

- a kill mode `FAULT_MODE=short`: at call N the shim runs a write with
  half its length, then sends `SIGKILL`, so the file ends in a torn
  record. The default mode kills before the call runs and never leaves
  one. At a sync, truncate or `name` call the two modes are the same.
  Rows L1 to L4 and C1 (k) run every fault point in both modes;
- the shim logs the `fallocate` mode, so a punch (`FALLOC_FL_PUNCH_HOLE`)
  can be told from a preallocation;
- a fourth class of call, `name`, counts `rename`, `renameat`, `renameat2`,
  `link` and `unlink` on the archive's path and its temporary names, and
  `fsync` of the archive's directory. v6 calls these through libc's
  functions, not a raw `syscall`, so the shim sees them;
- new driver scenarios `refused-open`, `addresume`, `tick2`, `index`,
  `punch`, `rebase` and `convert` (rows below), and the `twouser` cases
  ported to v6; `checkpoint` and `vacuum` stay for the v5 runs;
- the check retries a read that returns `Error::Evicted` under a live
  writer after `refresh`, and counts `Error::Corrupt` as a failure;
- the `targeted` call numbers are recomputed from v6's traces.

**Where.** "Linux" means the iop SystemsLab instance as the fixed-v5 entry
ran it: tag `ec2-c7i-xlarge` (c7i.xlarge), Debian 13, with ext4 and xfs each
made fresh on an 8 GiB loop device (`losetup --direct-io=on`); every Linux
row runs on both filesystems. "macOS" means the Mac of Gate 2 (APFS, Apple
M4 Max) running the row's test under `cargo test`. The shim names files
through `/proc/self/fd`, so every row that uses it runs on Linux only.

**Fault points.** For a SIGKILL row, in each kill mode: calls 1 to 20 of the armed window, 60
more spread over the rest, every sync, truncate, `fallocate` and `name` call
with the call before and after it, and a control point at which the child
runs to the end and is then killed. A SIGKILL leaves the kernel's page cache
intact, so these rows test what the file holds when the writer dies at each
call, not what survives a power cut, which neither gate stages.

| Row | Condition (v5 result) | Test on v6 | Red when | Runs on |
|---|---|---|---|---|
| F1 | Audit finding 1: a `close()` in the writer's process drops SQLite's lock, and a refused open then deletes the live `-wal`. v5: reproduced by the audit on macOS; committed rows were lost. `refused-open` at 9a5fd14 (fixed-v5 entry, section 2, "Gate 1 harness on v5"): both opens from the writer's process are refused with `InUse`; from a second process `ArchiveMut::open` is refused with `InUse` but its dropped connection checkpoints the `-wal` and unlinks it; `Writer::open` then fails with a disk I/O error. Of the ticks acknowledged after the second process (101 to 200), 158 to 200 are missing (macOS, 4 of 4 runs; ext4, experiments 01a23dd3-462a-711c-f0df-634630189c57 and 01a23df0-4fd7-71cb-c651-093630370418) | `refused-open`: a v6 `Writer` in a child appends. In the child's process a thread opens and closes the archive with `std::fs::File`, `sniff` and `Archive::open`. Then `ArchiveMut::open` and `Writer::open`, from the child's process and from a second process, are refused with `Error::InUse`. The child is killed, and every acknowledged tick reads back. On Linux the shim also records that the refusing opens make no counted call on the archive's files | The writer lock taken with `fcntl(F_SETLK)` instead of `flock`: the thread's `close()` drops it, and the second writer is admitted | macOS and Linux |
| F2 | Audit finding 2: an `immutable=1` handle reads pages rewritten under it. v5: confirmed by the audit, and with two real accounts by the fixed-v5 entry (row L7) | FORMAT-v6 §15, finding 2, cases (a) to (h): (a) a mutated byte in a segment, an index and a tick record fails its CRC, and a truncated last record reads as the end of the log; (b) a reader holding a view of a finished v6 archive, while a writer in another process appends, punches and rebases, gets the view's answer or `Evicted` and never other bytes; (c) an in-place conversion of a v5 archive whose `-lock` a v5 writer holds is refused before any SQLite open; (d) a finished v5 archive in a directory the reader cannot write, on a writable filesystem, is refused by `Archive::open` and `rewrite::copy_forward`; (e) through a read-only bind mount both open it with `immutable=1`, and while the copy reads, an edit by a v5 build and an in-place conversion through the writable path are refused, also through a symlink; (f) on a read-only mount, a v5 archive with a `-wal` and no `-shm` (directly and through a symlink) and a copy with a hot `-journal` are refused; (g) `Archive::open` of a v5 archive a v5 writer holds in another process succeeds, as of one commit; (h) a hot-`-journal` copy on a writable filesystem is refused by `Archive::open` and converted, rolled back, by `ArchiveMut::open`. The v5 writers are a helper built against dendro 0.8.3 | Per case, as §15 says: (a) a CRC check removed; (b) the blob CRC check removed, so a punched range reads as zeros; (c) `-lock` not taken; (d) and (h) today's fallback restored; (e) the shared lock dropped or released before the copy has read the source, or `-lock` looked up beside the path as given (the symlink half); (f) the `-wal` check dropped, sidecars checked beside the path as given (the symlink case), or the `-journal` check dropped; (g) the shared lock taken on every open | (a), (b), (c), (g), (h): macOS and Linux. (d): macOS and Linux, as an unprivileged user (as root, `ReadOnlyDir::new` in `tests/read_only_media.rs` returns `None` and the case is skipped). (e), (f): Linux, as root or unprivileged under `unshare --user --map-root-user --mount`; (e)'s read-only disk image half on macOS |
| F3 | Audit finding 3: copies made by `vacuum_into` and `serialize` are rollback-journal files, not WAL | `snapshot_into` of a live v6 archive, a `serialize` image written to a file, an in-place conversion's result and a `rewrite::copy_forward` copy: each is a v6 file that a `Writer` opens and appends to while a reader in another process refreshes and reads every appended tick | `snapshot_into` writing no final `Index`, so neither the reader nor the writer can open its copy | macOS and Linux |
| F4 | Audit finding 4: the `-wal` keeps its high-water size; the audit measured 21,218,032 bytes after one 20 MiB seal | One source, a 64 MiB seal, then `evict_before` of that segment and an `Index`. While writing, after a SIGKILL and after a reopen, the directory holds `<path>` and no other file, apart from create's and a rebase's temporary files while they run. Allocated bytes after the eviction's `Index` are at most the value before the seal plus 16 MiB (one preallocation chunk) plus two filesystem blocks. The seal is 64 MiB, not the audit's 20 MiB, so that the mutation's 64 MiB is above the bound's 16 MiB chunk | Skipping §10.3's punch after the `Index`, so the 64 MiB stays allocated | macOS and Linux |
| F5 | Audit finding 5: ticks dropped on a failing disk are reported as `Ok`. v5: fails; with `EIO` on every `-wal` sync after tick 100, 29 acknowledged ticks were missing, on ext4 and xfs | Row L6 on Linux. On macOS, a full RAM disk, as the audit used: no tick acknowledged by `sync` is missing, `dropped_ticks` equals the ticks not in the file, and a non-tick commit that succeeds between failed ticks does not reset the consecutive-failure count | Resetting the count on any commit, or not counting a dropped tick | macOS and Linux |
| F6 | Audit finding 6: a panic in a caller closure kills the writer silently | A `StreamFilter` that panics on the 100th tick, and separately an encoder that panics in a seal: the next writer call returns an error that names the panic, and every tick acknowledged before it reads back | Removing the `catch_unwind` around caller code: the writer thread dies, and the call reports only that the writer is gone | macOS and Linux |
| F7 | Audit finding 7: a stream named twice in one seal batch stops the writer | A seal batch that names one stream twice seals it once; the writer keeps accepting ticks, and the stream's rows read back once | Removing the deduplication: the second `Segment` fails §5.2's `seq` order check, the record is refused, and the writer stops | macOS and Linux |
| F8 | Audit finding 8: `add_source` and `resume_source` are several commits. v5 (`addresume` at 9a5fd14, ext4, experiment 01a23df0-4fd7-71cb-c651-093630370418): fails; 15 of 24 points leave a torn source. `add_source` is four commits, and a kill after the first is durable and before the fourth is (9 points) leaves the added source without whichever of its session, heartbeat and `encoder` had not committed; `resume_source` is three (`complete = 0`, the session entry, the beat), and a kill after the first is durable and before the third is (6 points) leaves the resume half applied. No acknowledged tick is missing at any point | `addresume`: SIGKILL at every write and sync of `add_source`, and separately of `resume_source`. After each, an added source is absent, or present with its metadata (`writer_sessions`, `encoder`), heartbeat interval and beat; a resume's `complete = 0`, session entry and raised beat (`start_heartbeat`) are all present or all absent | `AddSource` written in one record and `SetHeartbeatInterval` and `Beat` in a second: a kill between them leaves a source without its heartbeat | Linux |
| F9 | Audit finding 9: a seal that keeps failing is never surfaced | An encoder that fails every seal of one stream: that stream's deferred-seal count rises with each attempt and is readable from the writer, and the other streams seal | Not incrementing the count | macOS and Linux |
| F10 | Audit finding 10, and the Linux case "SIGKILL during create". v5: fails; all 51 points tried at calls 1 to 127 left a file no open accepted, and `create` then refused the name (ext4) | `create`: the shim armed from process start; SIGKILL at every write, sync and `name` call of create and of the first five ticks. After each, the name holds a valid archive or nothing (a `.dendro-create-*` file may remain), and `create` of the name then succeeds | Writing the magic, header and index directly at `<path>` instead of under a temporary name followed by a rename | Linux |
| F13 | Audit finding 13: a tick's per-source fallback gives up atomicity across sources. v5 (`tick2` at 9a5fd14, ext4, experiments 01a23dd3-462a-711c-f0df-634630189c57 and 01a23df0-4fd7-71cb-c651-093630370418): the two-source ticks pass, 894 of 894 kill points, since each is one commit; the unknown-source tick fails: the known source's 4 rows are written, and `wal_tick` and `sync` both return `Ok` (also on macOS). The `tick2-split` mutation reports torn ticks at 639 of 1,292 points | `tick2`: two sources, SIGKILL at every write and sync of 50 two-source ticks; after each, every tick has rows for both sources or for neither. And a tick naming an unknown source writes nothing (the file's size and last record are unchanged), with an error that names the source | Writing each source's rows as their own commit, as the v5 fallback does | `tick2`: Linux. The unknown-source test: macOS and Linux |
| F14 | Audit finding 14: a `seq` above `i64::MAX` wraps through `as i64` | A segment with `seq = u64::MAX` written, indexed, reopened, copied by `snapshot_into` and read back equal; a `source_id` above `u32::MAX` from the API is refused | One checked conversion replaced with `as` | macOS and Linux |
| L1 | SIGKILL during a seal. v5: passed; 81 of 81 points and 10 of 10 targeted, on ext4 and xfs | `seal`: 600 ticks of four streams live, then one seal of all four and its sync; the fault points include every `fallocate` (preallocation, and the punch of the tick records the seal retired) | The `Segment` operation not raising `wal_floor`, with a `RetireRows` record after it doing so: a kill between the two leaves live rows that a segment covers. The probe's `CRASHPROBE_MUTATE=cover` must also report covered rows | Linux |
| L2 | SIGKILL during an index write. v5's counterpart, a checkpoint: passed; 81 of 81 and 116 of 116 targeted | `index` (in place of `checkpoint`): 3,000 ticks with a seal every 500, so FORMAT-v6 §4.3's cadence writes several `Index` records; SIGKILL at every write and sync of each `Index` and of the record after it, in both kill modes. The run fails unless at least one `short` point left a torn final record (it fails §2.2's validity check before the recovery open) | §4.2 step 2 treating a torn last record as `Corrupt` instead of searching back for the last valid one: a `short` kill inside an `Index` write then leaves an archive no open accepts | Linux |
| L3 | SIGKILL during a punch. v5's counterpart, `incremental_vacuum`: passed; 81 of 81 and 13 of 13 targeted | `punch` (in place of `vacuum`): 1,000 ticks sealed every 100, then `evict_before(901)` and the `Index` after which §10.3 punches; SIGKILL at every punch, with the call before and after it. The run fails unless, at some kill point, at least one punched range lies after the last `Index` written before the eviction commit (the driver logs the ranges and the index offsets) | Punching a record once the eviction commit is written, before an `Index` after it is (dropping that condition of §10.2): a kill between the punch and the `Index` leaves zeros between the newest durable `Index` and the last record, and every open, the writer's included, fails with `Error::Corrupt` (FORMAT-v6 §4.2 step 4) | Linux |
| L4 | SIGKILL during a rebase. v5 has no rebase | `rebase`: a finished archive whose dead and punched bytes are over 25% of its apparent size, closed so that §10.6 rebases it; SIGKILL at every write, sync and `name` call of the rebase, the `Superseded` append included. After each, the path opens with every acknowledged tick, and the next writer removes a stale `<path>.dendro-rebase` | Writing the rebased content over `<path>` in place (truncate and rewrite) instead of under a temporary name followed by a rename | Linux |
| L5 | `EIO`, once. v5: passed; 7 of 7 single-`EIO` runs and 4 of 4 `EIO`-then-SIGKILL runs, on ext4 and xfs | `ioerr`: after 100 ticks, `EIO` from the Nth `fdatasync` (N = 1, 2, 3, 10) or the Nth write (N = 1, 5, 50), the call not run: all 300 ticks are present. `eio-kill`: `EIO` from the Nth `fdatasync`, SIGKILL at the next call: every acknowledged tick is present | After a failed write, advancing the append offset without rewriting the record: the next record lands after a gap, the forward read stops at the gap, and the ticks after it are missing | Linux |
| L6 | `EIO`, persistently: audit finding 5 on Linux. v5: fails, as row F5 says | `ioerr` with `FAULT_MODE=eio-from`, `EIO` from every `fdatasync` after tick 100: every tick acknowledged by `sync` is in the file, `dropped_ticks` equals the ticks not in it, and the writer reports the error once the consecutive-failure limit is reached | Acknowledging a tick whose commit failed, as v5 does | Linux |
| L7 | Two real user accounts. v5: fails; `bob` read `alice`'s finished archive from a directory `bob` cannot write, `Archive::open` fell back to `immutable=1`, and while `alice` wrote, 816 of 872 passes were unsound (818 of 875 in a second run); with `alice` as the reader, every pass was sound | `twouser` on ext4, directory `alice:alice` 0755, files 0644. A: `bob` holds one `Archive` on `alice`'s finished v6 archive while `alice` resumes it and writes for 35 s with seals, retention and a rebase at close; every pass returns sound rows or `Evicted`, and none returns a wrong row or `Corrupt`. B: the same with a fresh handle per pass. C, the control: `alice` reads. D: `bob`'s `Archive::open` of `alice`'s finished v5 archive (written by the 0.8.3 helper) is refused with SQLite's error, because the filesystem is writable (FORMAT-v6 §14.2) | A and B: the blob CRC check removed. D: today's `immutable=1` fallback restored, with `alice`'s 0.8.3 helper resuming and writing the v5 file meanwhile, which gives unsound passes as v5's case A did | Linux |
| C1 | Conversion on open (new in v6; no v5 counterpart) | FORMAT-v6 §15, conversion cases: (i) `Archive::open` of a v5 archive adds no row to it, leaves a finished one with no sidecar and its directory unchanged, and leaves nothing in the temporary directory after the handle drops; (j) two processes converting one file, the second paused by a hook after its first sniff until the first has returned and dropped its handle (then nothing is left beside the archive), and 100 runs with no hook (exactly one converts); (k) `convert`: SIGKILL at every write, sync, truncate and `name` call of an in-place conversion, after which the path holds the v5 archive (stamped after step 6) or the v6 copy, each with every committed row as the v6 build reads it; (l) a 0.8.3 `Writer::open` of the path started while the conversion is paused after step 4 is refused once the conversion finishes, and writes nothing; (m) the conversion cache, (n) the hard-link refusal and (o) the conversion registry, as FORMAT-v6 §15 gives them | (i) the copy written beside the input; (j) step 2's second sniff dropped (the hooked case); (k) the copy written over the path without a temporary name and rename; (l) step 6's stamp skipped, so the helper opens the replaced file and its commits are lost; (m) the `-wal`'s stamp (size, mtime and ctime) left out of the cache key, so the reopen after the helper's commit returns the old copy, or a created empty `-wal` treated as a change, so an unfinished file with no sidecar converts twice; (n) step 1's link check removed; (o) `sniff` bypassing the conversion registry | (i), (j), (l), (m), (n), (o): macOS and Linux. (k): Linux |
| C3 | A `Writer` older than 0.8.0 on a rollback-journal file during an in-place conversion (FORMAT-v6 §14.3, "A live writer on the input"): it holds no SQLite lock between commits, so the conversion admits it, and none of its later commits may land outside the v6 file. No v5 counterpart | A helper built against dendro 0.7.1 opens a `vacuum_into` copy (rollback journal) with `Writer` and commits ticks. An in-place conversion runs and is paused by a test-support hook after step 5 for at least 20.3 s plus one helper tick interval (four 5 s busy waits and 10 + 50 + 250 ms of backoff; the test uses 25 s); the helper's tick queued during the pause is dropped: 0.7.1's writer reports per-tick failures only through its log and its test-support commit count (`commits_for_test()`), which must not advance. The conversion completes; the helper's next commit fails with `SQLITE_READONLY_DBMOVED` and the count again does not advance. Step 4 can meet a helper commit and fail with `Error::InUse` (1 s busy timeout against the helper's 5 s); the driver retries the conversion. The v6 file holds exactly the ticks committed before step 4 | Closing the conversion's SQLite connection after the copy and before the stamp: the helper's commit during the pause succeeds, and its tick is not in the v6 file | macOS and Linux |
| C2 | Recovery at random points (no v5 failure; kept from the earlier correctness checks) | `append-until-killed` ported to v6, killed at random points, 100 runs per filesystem: every acknowledged tick is recovered, and the next writer opens and appends | The next writer not truncating a torn tail before its first append: its records follow the torn bytes, the forward read stops there, and its ticks are missing | macOS (APFS) and Linux |

Audit finding 11 (the macOS sync) is about v5's write path, which a v6
build does not have; v6's sync is FORMAT-v6 §7. Its only failure mode is
power loss, which neither gate stages. FORMAT-v6 §15 lists a syscall-trace
test of the calls, and Gate 2's W1 measures the cost.

Audit finding 12 is not reachable through the copy-forward's read open
(FORMAT-v6 §14.2): `Archive::open` holds its read-only connection while it
opens the finished-read handle, so a failed handle's close cannot take the
lock a checkpoint needs. Reopen it as a row if that open is restructured.

Not covered by Gate 1: power loss on any platform; Linux's behaviour after a
real failed `fsync`, where the kernel may drop the dirty pages (the shim
fails the call without running it; a device that fails writes, such as
`dm-flakey`, would test it); and the shim's rows on macOS.

### Gate 1 results (2026-12-08)

Every row passed on every platform it names, and every row has a mutation
that turned it red. Two defects in v6 were found (by rows F5 and L6, and by
row C1 (m)) and fixed before the final runs; they are described below. For
nine rows the mutation named in the table above did not turn the test red
as written;
"Mutations" below says which, why, and what turned the row red instead.

**What ran.** The library at 62affef: `main` at bb6d963 plus this entry's
two fixes. Commits after it change the probe, `run.sh` and
`tests/read_only_mount.rs` (a hang in the test, below), rustdoc,
CHANGELOG.md, README.md and FORMAT-v6.md. 6951080 and the commits after it
also change the error `SourceWriter::sync` returns for a dropped tick
(`Error::DroppedTicks` instead of `Error::Message`), the writer's text for
its consecutive-failure stop, and the test of the dropped-tick `sync`; the
`L6-sync` mutation, rebuilt on that code, is red at `writer_policy.rs:181`
on macOS. Linux runs are
experiments on the iop SystemsLab instance, context
01a2567c-fbf2-70a3-9c81-454703d3035d, tag `ec2-c7i-xlarge`, ext4 and xfs
each made fresh on an 8 GiB loop device. Each job builds the probe from a
tarball of the commit it names, recorded in `commit.txt` in its artifact.
macOS is an Apple M4 Max on macOS 27.2.1 (APFS): the full suite,
`cargo test --all-features -- --include-ignored` with the old-format helper
from `tools/old-format-helper` (661 passed, 0 failed), and the probe's
scenarios without the shim.

The fault points follow the rule above (calls 1 to 20, 60 spread over the
rest, every sync, truncate, `fallocate` and `name` call with its
neighbours, and the control), taken from each run's own trace, so no call
number is fixed in advance; the `targeted` lists are used only by the v5
groups.

**The v5 arm.** `main` has no measurement branch with a `DENDRO_FORMAT`
switch, so the v5 column is the probe at 3dc5c1b built against dendro at
3dc5c1b (format v5, WAL mode), run by `crashprobe/gate1-v5-spec.toml` on
the same tag and filesystems. It agrees with the fixed-v5 entry: the same
rows fail, with the counts below.

**Defects found and fixed.**

- Rows F5 and L6: `SourceWriter::sync` returned `Ok` after a tick of its
  source had been dropped (its commit failed after the writer's retries).
  On a full 64 MiB APFS RAM disk, 29 ticks acknowledged by `sync` were not
  in the file (reproduced on 62affef with the `L6-sync` patch as it stood before
  6ffb801, which restores
  the old `sync`: `missing_acked=29`). 71b2a4f makes `sync` return an error for ticks of its
  source dropped since the previous `sync`; the writer goes on,
  `dropped_ticks` still counts them, and 30 consecutive drops still stop
  the writer. After the fix no acknowledged tick was missing (macOS
  `fulldisk`; Linux `ioerr6`, `eio-from`). Test:
  `writer_policy::a_sync_after_a_dropped_tick_is_an_error_and_the_writer_goes_on`.
  e6b6678 keeps `Subscriber::sync`, `finish` and `finalize` on a barrier
  without the check, so they behave as before. This changes what `sync`
  returns; the CHANGELOG entry is under `[Unreleased]`.
- Row C1 (m): the conversion cache key held each sidecar's ctime. SQLite
  running as root calls `fchown` on each `-wal` and `-journal` it opens,
  which sets the ctime, so every `Archive::open` by root of a live v5 file
  converted it again. `tests/convert.rs:362` failed 6 of 6 runs on ext4 as
  root (SystemsLab jobs run as root; experiment
  01a256c4-9e6d-718e-37d3-6a2e8391c2e0, at d280b7f, with a diagnostic patch
  that printed the key, since removed).
  29e182a leaves the ctime out; the key keeps each sidecar's size and
  mtime and the first 32 bytes of `-wal`. The gate table's C1 (m) text
  describes the key as it was before this change.

**Harness faults found during the runs.**

- `tests/read_only_mount.rs` (F2 (e)) hung on Linux. Its paused read
  waited on a barrier that only the conversion's `AfterFirstSegment` hook
  reaches, and the test had opened the same file just before, so the
  paused open was a conversion cache hit that copied nothing. Every Linux
  run of the file hung until cancelled (experiments 01a256a2-5708 to
  01a256a2-5a45 ran for over two hours), including the `cargo` group once
  `tests/convert.rs` stopped failing ahead of it. The same wait hung in a
  scratch test on macOS. d91035b clears the cache before the paused read
  and fails the test if the hook is not reached in 60 s; `run.sh` puts a
  timeout on the Linux `cargo test` runs.
- An ext4 `index` sweep (experiment
  01a2569a-84f4-71a4-651e-4fb5374a7c9d, at b14688e) failed one point in
  each kill mode: the check's next writer got `Error::InUse` after the
  child had been killed and reaped. The sweep runs four points at a time
  in one process, and a child that one worker spawns holds, until it
  execs, the `flock` that another worker's check holds at that moment
  (FORMAT-v6 §8.1). The same appeared in the F10 and L2 mutation runs.
  080d488 retries that open for up to a second and records the retries in
  `notes`. The `index` sweep at 62affef, run before this change, met no
  such point (9,024 of 9,024 in each mode on both filesystems); `index`
  and `create` were run again at 080d488 with the same counts, and no
  point needed the retry.

**Results.** Counts are passing points of all points, per kill mode
(`kill` / `short`) where the row runs both. A point passes the common
check (no acknowledged tick missing, no duplicate or wrong row, the
read-only open, recovery open, `verify(Full)` and the next writer clean)
and the scenario's own check.

| Row | v6, Linux ext4 | v6, Linux xfs | v6, macOS | v5, Linux ext4 and xfs |
|---|---|---|---|---|
| F1 | 5 of 5 runs: the thread's opens succeed, all four writing opens are `InUse`, `counted_calls 0` in both processes (same-process count taken idle, `thread_calls=0`), no tick lost | 5 of 5 | pass | fails: the second process's open loses ticks (1 of 1 run per filesystem) |
| F2 (a), (c), (d), (g), (h) | pass (suite as root, 662 passed, 0 failed; (d) as an unprivileged user) | pass (same) | pass (suite) | audit finding 2 |
| F2 (b) | `view`: 5 reads equal to the view, 812 `Evicted`, 0 other bytes, while the writer in another process committed 78,461 ticks | 5 equal, 777 `Evicted`, 0 other | 5 equal, 769 `Evicted`, 0 other; library test passes | audit finding 2 |
| F2 (e), (f) | `tests/read_only_mount.rs` as root: 2 of 2 pass | 2 of 2 pass | (e) disk-image half passes | audit finding 2 |
| F3 | `copies`: each copy opens and takes appends that a reader in another process reads; suite passes | same | `copies` and `convert_writable` pass | audit finding 3 |
| F4 | pass (suite) | pass (suite) | `space::a_64_mib_seal_evicted_gives_its_blocks_back` passes | 21,218,032-byte `-wal` (audit) |
| F5 | as L6 | as L6 | full 64 MiB RAM disk: 2,099 acknowledged, 30 dropped, `dropped_ticks` 30 = ticks not in the file, 0 acknowledged missing, 29 clock-offset commits between failures did not reset the count | 29 acknowledged ticks missing |
| F6, F7, F9 | pass (suite) | pass (suite) | pass | audit findings 6, 7, 9 |
| F8 | 7 / 7 points | 7 / 7 | addresume control passes | 9 of 24 pass |
| F10 | 25 / 25, and 25 / 25 at 080d488 | 25 / 25, and 25 / 25 at 080d488 | (Linux only) | 30 of 81 pass |
| F13 | 151 / 151, no torn tick; unknown-source tick writes nothing and leaves the last record | 151 / 151 | unknown-source test and `tick2` control pass | two-source ticks 894 of 894; the unknown-source tick writes the known source's rows |
| F14 | pass (suite) | pass (suite) | pass | audit finding 14 |
| L1 | 73 / 73 | 73 / 73 | (Linux only) | 81 of 81, 10 of 10 targeted |
| L2 | 9,024 / 9,024; 2 `short` points left a torn final `Index` | 9,024 / 9,024; 2 torn final `Index` | (Linux only) | checkpoint: 81 of 81, 116 of 116 targeted |
| L3 | 71 / 71; 61 points with a punch past the pre-eviction `Index` | 71 / 71; 61 | (Linux only) | vacuum: 81 of 81, 13 of 13 targeted |
| L4 | 16 / 16 | 16 / 16 | (Linux only) | no rebase in v5 |
| L5 | `EIO` once: sync 4 of 4, write 3 of 3; `EIO` then kill 4 of 4 | same | (Linux only) | 4 of 4, 3 of 3, 4 of 4 |
| L6 | 1 of 1: every acknowledged tick present, `dropped_ticks` equals the ticks not in the file, limit error reported | 1 of 1 | (Linux only) | fails |
| L7 | A 446 of 446 passes sound; B 288 of 288; C 367 of 367; D1 40 of 40 opens refused by SQLite; D2 279 of 279 sound | A 341 of 341; B 144 of 144; C 405 of 405; D1 40 of 40; D2 279 of 279 | (Linux only) | A: 57 of 876 sound (ext4), 57 of 878 (xfs); B 448 of 449, 446 of 447; C all sound |
| C1 (i), (j), (l), (m), (n), (o) | pass (suite, as root) | pass (suite, as root) | pass | no counterpart |
| C1 (k) | 42 / 42 | 42 / 42 | (Linux only) | no counterpart |
| C3 | pass (suite) | pass (suite) | pass | no counterpart |
| C2 | 100 / 100 runs | 100 / 100 | 100 of 100 runs | no failure |

The `short` mode left a torn final write at many points (for example 6,010
of 9,024 in `index`, 44 of 73 in `seal`); every one recovered.

Experiments, v6 at 62affef unless noted:

| Group | ext4 | xfs |
|---|---|---|
| plan | 01a256db-663d-713f-dd0f-d1b2b2fa611f | 01a256db-7039-7151-9783-81727e0d8f83 |
| ioerr6 (L5, L6) | 01a256db-670c-71b1-3cbd-5788ea24948a | 01a256db-70e6-7156-58a4-60c1b10645f0 |
| refused6 (F1) | 01a256db-67bf-71dc-0c82-235a7a099260 | 01a256db-719a-71bf-70d6-15013b53fcf6 |
| twouser6 (L7) | 01a256db-686c-71e2-93db-d75fb737ce9f | 01a256db-7236-7177-82b0-cbaf02206ca6 |
| sweep create (F10) | 01a256db-69d7-7151-62f2-27e127429b41; 01a25701-716f-7101-2b37-f58af26f5c53 at 080d488 | 01a256db-73b8-71e4-9059-7b98d32acfdf; 01a25701-730a-71ce-7f14-8ee32376a0ca at 080d488 |
| sweep seal (L1) | 01a256db-6a81-7114-4eb9-9802e8ba48c5 | 01a256db-7456-71f2-a32d-ca59b199cb5f |
| sweep index (L2) | 01a256db-6b28-7130-1d44-ae2609350327; 01a25701-70a2-7116-c0db-c7ea62fa2bd9 at 080d488 | 01a256db-7502-71d8-1299-ce279ef84c32; 01a25701-7238-7159-2e7d-e9d07da5eb92 at 080d488 |
| sweep punch (L3) | 01a256db-6bdd-7139-ec44-92b6d71edf25 | 01a256db-75a2-7195-b9cd-ce8241a163f1 |
| sweep rebase (L4) | 01a256db-6c8a-7173-5215-d477fc6e28f6 | 01a256db-7660-711f-175e-cc5883f37d93 |
| sweep convert (C1 (k)) | 01a256db-6d26-71e2-1834-6f2d576cade6 | 01a256db-7701-7173-9d83-dec30f91648b |
| sweep addresume (F8) | 01a256db-6e1c-718b-793b-68be35dddc7c | 01a256db-77f1-7128-cfbd-02bc109057a8 |
| sweep tick2 (F13) | 01a256db-6ecf-710b-05bc-0be2a0f32159 | 01a256db-788e-71f5-6459-fd61fc28bf49 |
| sweep random (C2) | 01a256db-6f8b-719a-6e38-671c3ce013cb | 01a256db-7940-710f-4c90-6e67408b30ca |
| procs (F2 (b), F3), at 47eed9b | 01a256f5-6485-71ca-6e5a-f4cfdddee6dc | 01a256f5-652b-7112-f035-96b5b8d71b23 |
| cargo (suite, clippy), at d91035b | 01a25738-ca53-710f-3cf5-3c1ea7be3c6d | 01a25738-cb9f-7186-586f-1f5bf3df7d73 |
| romount (F2 (e), (f)), at d91035b, da7d9ba and 60e43fa | 01a25738-c9ab-7120-ee4b-df07b96aa30b; 01a25741-c7fd-7192-fb45-f9a769f43685; 01a25750-2768-71c1-05d7-89b44a127a5a | 01a25738-cafa-714f-9719-1db3eb2ab01c; 01a25741-c8a3-71c2-87a5-651efa974d8f; 01a25750-2809-71da-7b1e-786a7b0f215b |

The romount runs at d91035b report failure because `run.sh` expected three
tests; Linux compiles two, and both passed. da7d9ba corrects the count.
At 60e43fa the test requires the helper's refusal to be 0.8.3's `InUse`
(before, any helper failure counted); it passes, and `F2e-1` is red at
line 324 (experiment 01a25750-28a4-71cb-5a58-f89c70d714cb).

v5 at 3dc5c1b (`gate1-v5-spec.toml`):

| Group | ext4 | xfs |
|---|---|---|
| kill (L1, L2, L3) | 01a2568d-9082-7185-7968-c261ded351dc | 01a2568d-94a3-7182-ccd1-262df314a6ea |
| targeted | 01a2568d-9131-7158-7a2e-2e9e54947d38 | 01a2568d-9549-71e7-777e-cde010bbf0ae |
| create (F10) | 01a2568d-91cf-7160-4d40-789ceae28893 | 01a2568d-9605-7198-96b6-ff65373a6171 |
| ioerr (L5, L6) | 01a2568d-92b2-713c-3aff-58060b008a3e | 01a2568d-96ca-71e8-9a9b-54671b09a809 |
| gate1 (F1, F8, F13) | 01a2568d-9352-71bf-911d-e1ead3313497 | 01a2568d-97bd-71c2-537c-e9f91a998226 |
| twouser (L7) | 01a2568d-93f6-713c-00bb-ba82bc7b56d4 | 01a2568d-988c-71a5-4846-703f9e20872d |

**Mutations.** Each patch is in `crashprobe/mutations/`, named for its row.
Probe rows ran on ext4 with the spec's `MUT` parameter, which inverts the
verdict, and each log was read to confirm the row's own check failed.
Library-test rows ran on macOS under `cargo test --features test-support`
with the patch applied to a copy of the tree at 62affef; red means the
named test failed at the line given.

| Row | Patch | Where it ran | Red as |
|---|---|---|---|
| F1 | `F1` (`fcntl(F_SETLK)` in place of `flock`) | Linux 01a256db-7a41-711f-6680-0745b995ba59; macOS probe | Linux: 5 of 5 runs fail; all four writing opens admitted, each making 28 counted calls. macOS: all four admitted after the thread's `close()` |
| F2 (a) | `F2a-1`, `F2a-2`, `F2a-3` (one CRC check each) | macOS | each turns a different test red: `a_flipped_byte_in_any_record_kind_fails_its_checksum`, `view_consistency` `damaged` (2 tests), `a_final_record_torn_inside_its_body_reads_as_the_end_of_the_log` |
| F2 (b) | `F2b` (blob CRC check removed) | macOS, library test and `view` | `space.rs:411`; `view`: 711 reads returned bytes that are not the view's |
| F2 (c) | `F2c` (`-lock` not taken) | macOS | `convert.rs:448`: the refusal now comes from SQLite (`sqlite_opens` 1) |
| F2 (d) | `F2d` (today's fallback restored) | macOS | `convert/tests.rs:367` |
| F2 (e) | `F2e-1`, `F2e-2` | Linux 01a25738-cc48-71df-147a-378863760776, 01a25738-cce7-7123-0e1f-9de5b37d5ff2 | `read_only_mount.rs:321` at d91035b: the helper's `Writer::open` admitted while the copy reads (`F2e-1`), and through the symlink (`F2e-2`) |
| F2 (f) | `F2f-1`, `F2f-2`, `F2f-3` | Linux 01a25738-cd87-717e-2e47-22527e4b9402, 01a25738-ce2f-71c9-047e-f0f2ddd7d547, 01a25738-cecf-71ab-06ce-db293ee5f53f | `read_only_mount.rs:468`: `Archive::open` reads the `-wal` file (`F2f-1`) and the symlink (`F2f-2`); `:469`: the hot `-journal` gives a SQLite malformed error, not a refusal (`F2f-3`) |
| F2 (g) | `F2g` (shared lock on every open) | macOS | `convert.rs:471`: `InUse` |
| F2 (h) | `F2h-2` (fallback restored and `-journal` check dropped) | macOS | `convert/tests.rs:439` |
| F3 | `F3-alt` (copy left under its temporary name) | macOS `copies` | `COPIES ok=false` |
| F4 | `F4-alt` (no punch after the `Index`, nor after the commit) | macOS | `space.rs:90` |
| F5 | `F5-1` (any commit resets the run), `F5-2` (dropped tick not counted) | macOS | `writer_policy.rs:149`, `:150` |
| F6 | `F6-1` (no `catch_unwind` around closures), `F6-2` (none around the encoder) | macOS | `writer_policy.rs:209`, `:516` |
| F7 | `F7` | macOS | `writer_policy.rs:240` |
| F8 | `F8` (`AddSource` and the heartbeat in two records) | Linux 01a256db-7af2-7120-f260-c9ac545bf31f | 3 of 10 points leave the added source without its heartbeat interval and beat |
| F9 | `F9` | macOS | `writer_policy.rs:278` |
| F10 | `F10` (written at `<path>`, no rename) | Linux 01a256db-7b97-7130-9755-d63cea509e8b | 2 of 24 points leave a file no open accepts (a third failed on the transient `InUse` that 080d488 retries) |
| F13 | `F13-1` (a commit per source); `F13-2` (and the up-front refusal removed) | Linux 01a256db-842e-716c-b12f-c4f8eaad9203; macOS | `tick2`: 150 of 301 points torn; `writer_policy.rs:79` and probe `tick2` under `F13-2` |
| F14 | `F14` (`source_id` conversion as `as`) | macOS | `writer_policy.rs:112`, `view_consistency.rs:389` |
| L1 | `L1` | Linux 01a256db-7c45-7125-7d13-cf674dc07e43 | 3 of 76 points per mode: 2,400 live rows a segment covers |
| L2 | `L2` | Linux 01a256db-7d04-716e-84f5-5852d2f575e8; macOS | 495 `short` points fail on the torn final record (2 of them also met the transient `InUse` at the next writer), against 248 that pass; the other 8,281 failed at `create` with `ENOSPC` once the failed points' files filled the 8 GiB device; `requirement=[FAILED torn_final_index=0]`; `v6/tests.rs:107` |
| L3 | `L3` | Linux 01a256db-7dbe-715a-bb11-70f45a69a04b | 13 of 1,021 points: every open, the next writer's included, reports the archive damaged at a punched record, and 400 acknowledged ticks are missing |
| L4 | `L4` | Linux 01a256db-7e80-7171-eac4-8111548bb211 | 1 of 17 points per mode: the path holds a file shorter than the magic (or no index), 800 ticks missing, and a `.dendro-rebase` file left |
| L5 | `L5` | Linux 01a256db-7f30-712a-e1b2-b91fdb1d7b74 | `EIO` once at sync 1, 2, 3, 10: `verify(Full)` finds 7,928 bytes that are neither a record nor punched |
| L6 | `L6`; `L6-sync` | Linux 01a256db-7ff1-7190-0c75-51e3fe7b636b, 01a256db-80ce-7198-d14d-1170472f681d; macOS | `L6`: 800 rows missing, `dropped_ticks` 0 against 200 not in the file. `L6-sync`: the syncs after ticks 101 to 129 return `Ok`; `writer_policy.rs:181` |
| L7 | `L7-AB`; `L4` for case B; `L7-D` | Linux 01a256db-816f-71a4-d32d-a2b50eb48083; 01a25750-26bc-712a-262b-c8280d0db4dc at 60e43fa; 01a256db-822e-71f2-1184-411901f00b2f | `L7-AB`: A 1 of 422 passes `Corrupt`, C 2 of 414, B sound (304 of 304). `L4`: B 1 of 194 passes `Corrupt`; A 2 of 627 and C 2 of 631 unsound (`L4` damages the file for every reader, the control included). `L7-D`: D1 40 of 40 opens admitted |
| C1 (i), (j), (l), (n), (o) | `C1i`, `C1j`, `C1l`, `C1n`, `C1o` | macOS | `convert.rs:228`, `:267`, `:326`; `convert/tests.rs:280`; `convert.rs:421` |
| C1 (k) | `C1k` | Linux 01a256db-82d9-7170-9e38-045b24db6838 | per mode, 2 of 42 points leave no readable archive and 1 a readable archive with none of the 450 acknowledged ticks |
| C1 (m) | `C1m-1b`; `C1m-2` | macOS | `convert.rs:368`; `convert.rs:349` |
| C3 | `C3` | macOS | `convert.rs:552` |
| C2 | `C2` | Linux 01a256db-8387-7184-7307-1c0103baf43b | 22 of 100 `short` runs: the next writer's tick reads back in none of the four streams |

Mutations that did not turn the row red as named:

- F3: `snapshot_into` writing no final `Index` (`F3.patch`). A copy with
  no final `Index` still opens, by scanning, and appends, so neither the
  library tests nor `copies` fail. The row's requirement (each copy is a
  v6 file a writer opens and a reader in another process reads) holds
  without that `Index`. `F3-alt` (the copy never renamed to its name)
  turns `copies` red.
- F4: skipping the punch after the `Index` (`F4.patch`). The 64 MiB are
  freed by the punch at the eviction commit (src/archive/v6/writer.rs, the
  commit-path `punch`), since the evicted segment is dead once that commit
  is written. Removing both punches (`F4-alt`) turns the test red.
- F13: a commit per source alone (`F13-1`) turns `tick2` red on Linux, but
  not the unknown-source test, because `wal_tick` refuses the unknown
  source before any commit. `F13-2` also removes that refusal.
- F14: the `seq` half. On v6, `seq` is `u64` from the API to the file, so
  there is no checked conversion to replace with `as`; only the
  `source_id` half has a mutation.
- F2 (h): restoring the fallback alone (`F2h-1`) stays green, because the
  `-journal` check refuses the hot journal; `F2h-2` drops both.
- C1 (m): the `-wal` stamp left out of the key (`C1m-1`) stays green,
  because the key's copy of the `-wal` header changes when the 0.8.3
  writer restarts the WAL. `C1m-1b` leaves out the header too and is red.
- L1: the named mutation (the `Segment` operation not raising `wal_floor`)
  changed nothing alone, because the seal retires the covered rows in its
  own commit. `L1.patch` also moves that retirement into a second commit.
- L3: the named mutation alone punched nothing before the `Index`, because
  the commit-time punch only takes runs of 1 MiB and the scenario's dead
  ranges are about 778 KB. `L3.patch` also drops that threshold.
- L7 B: removing the blob CRC check (`L7-AB`) left B sound, 304 of 304.
  Inferred, not observed: no pass met a punched range, since B reported no
  `Evicted`. Removing the
  final record's blob check (`F2a-3`, experiment
  01a25750-2617-71e1-1428-138bf9d528e6) also left B sound, 248 of 248. The
  rebase written over the path in place (`L4.patch`) turns B red.
- L7 D: restoring the `immutable=1` fallback made bob's 40 opens succeed
  (D1 red), but the reads during the 0.8.3 writer's run in D2 stayed
  sound, unlike v5's case A.

### Gate 2: performance and size

The W, R, Q and S criteria below are acceptance thresholds. v6 must not be
meaningfully worse than v5; they no longer choose between the formats.
"v6 within X of v5" means that v6's figure is worse than the v5 reference by
no more than X, and a v6 that is better passes by any margin. Each criterion
also keeps its prediction and the result that fails it. A failure is a
defect in v6: it is recorded here with its mechanism, fixed, and the
criterion is run again under the same rules.

The v5 reference is v5 as it ships today (0.8.4-alpha.0 at fd5f378), because
the question is whether a user moving from today's v5 gets something worse.
The fixed-v5 arm the fixed-v5 entry proposed is not run: no fixed v5 will
ship.

#### Method common to every criterion

- **Arms in one binary.** The measurement branch keeps the v5 code it starts
  from (0.8.4-alpha.0 at fd5f378) unchanged and adds v6 beside it. A
  test-only switch at create picks the format (the branch may read
  `DENDRO_FORMAT=5|6` there). The arms then share compiler, allocator,
  encoder and harness. The switch exists only on that branch, to build the
  v5 arms of both gates; a v6 release has no way to create or write a v5
  archive (FORMAT-v6 §14.1). On that branch the v5 arms read v5 files with
  the v5 code; R5 and Gate 1's conversion rows use the v6 open path, which
  converts.
- **Three v5 arms.** Every comparison runs three identical v5 arms (`v5a`,
  `v5b`, `v5c`) beside `v6a`. With only two, a v6 equal to v5 fails "no
  slower than v5 plus their difference" 22.6% of the time
  (`2026-11-18-single-file-log-container/false_nogo.py`, below); with three, the floor is
  wider and the reference is steadier.
- **Reference and floor.** For a statistic X (a median, a p90 or p99, a
  slope), the v5 reference is the median of X over the three v5 arms, and
  the floor is the largest pairwise difference of X among them.
- **Interleaving.** Every trial runs every arm once, on a fresh file where
  the criterion writes, and the starting arm rotates each trial. 15 trials
  per arm for every timing criterion.
- **Statistic.** Per trial, the median per-operation time, and the tail
  percentile a criterion names. The figure per arm is the median over trials
  of the trial values.
- **The rule for a timing criterion**, unless it says otherwise: v6 within
  T of v5, that is `v6 <= v5 reference + T`, where T is the larger of the
  floor and 3% of the reference.
- **Why a minimum effect.** The criteria make up to 87 timing comparisons
  (W1 9, W2 6, R1 3, R2 6, R3 3, R4 up to 24, Q1 up to 34, Q2 2). A simulation of
  identical normally distributed arms, each figure the median of 15 trials
  (run from `docs/journal`:
  `python3 -I 2026-11-18-single-file-log-container/false_nogo.py 200000`,
  seed 1), gives: a v6 equal to v5 fails `v6 <= reference + floor` 12.5% of
  the time with three v5 arms, and 1.6% after the reproduction rule below.
  Over 87 comparisons that is a 75% chance of at least one false
  failure. The 3% minimum effect removes most of that. Gate 2 measures what
  is left by applying the same rule to `v5c` as if it were the candidate,
  against `v5a` and `v5b` with their own floor (the placebo comparisons).
  The placebo failures are counted on the first set of 15 trials, before
  the reproduction rule, with the 3% minimum effect applied. If more than 4
  of the placebo comparisons fail, the floor is too narrow
  for these hosts: the run reports it, and the Gate 2 verdict waits for the
  owner. The limit is a choice, about 5% of 87, not derived: the rate with
  the minimum effect depends on each host's noise, which is unknown until
  the run. Without the minimum effect a two-arm placebo fails 22.6% of the
  time (about 20 of 87), more than the three-arm rule a candidate faces
  (12.5%), so the placebo errs toward reporting a narrow floor.
- **A failure must reproduce.** Before a criterion is recorded as failed, its
  comparison is run again as a second independent set of 15 trials, all
  arms. It fails only if it fails in both sets. A pass in either set is
  reported with both sets' numbers. For the criteria on I2 and I3 (R2, W3,
  S1 on `v6a`, S2, S3), which come from one 4-hour run, the second set is a
  second run of that input on the same filesystem.
- **Platforms.** APFS on the Mac the probe used (Apple M4 Max). ext4 and xfs
  in Debian 13 guests on the rack, each filesystem made fresh on a 24 GiB
  loop device with `--direct-io=on`, the stack the probe used, so the
  results compare with G1 and G2. Their absolute times describe that stack.
  Record the host of every Linux run; the probe saw per-tick time follow the
  host.
- **Cache state.** Warm: the file was read in full once before the trial.
  Cold: the page cache is dropped before the timed operation (`sync; echo 3
  > /proc/sys/vm/drop_caches` on Linux, `sudo purge` on macOS). A guest's
  drop does not drop the host's cache of the guest's disk, so cold results
  gate on APFS only and are reported for the guests.
- **Every number** is recorded here with its command, commit, host, trial
  count and cache state.

#### Correctness before measuring

Gate 2's criteria count only after Gate 1 has passed and the implementation
passes these checks on the inputs it is measured on:

1. **Copy-forward equivalence.** `rewrite::copy_forward` of each v5 input,
   and an in-place conversion of a byte copy of it, each compared with the
   source by an independent check (not the copier's own comparison): every
   segment's catalog fields and bytes, every live row, caller row, clock
   observation, bound and source field.
2. **Same answers.** Every query of Q1 and Q2 returns byte-identical results
   on the v5 file and its v6 copy.

The checks that were numbered 3 to 6 here before the split (crash recovery,
the mutated-byte checks, kills during close and during a punch, and the
audit finding 2 tests) are Gate 1's rows C2, F2, L3 and L4.

#### Inputs

- **I1, synthetic ticks.** DESIGN.md's mixed workload, as G1: one source, 26
  streams of 1,925-byte rows from a fixed seed, one commit per tick.
  `SealPolicy::default()` checked every tick, so each stream seals at its
  900-row cap, with the first segments shortened by the policy's stagger.
  Encoder: written in the bench binary, a Parquet file of two columns, `ts`
  Int64 and `row` Binary, through `segment::writer_props()`. (Not `Tags` in
  `src/bin/append-until-killed.rs`, which joins timestamps into a string and
  would make a seal nearly free.) Ticks are paced at one per 20 ms. Per
  trial and arm: 200 warm-up ticks, then 3,000 timed ticks (60 s), so every
  stream seals about three times and the 10 s timers of both arms (v6's
  `DURABLE_INTERVAL`, v5's `CHECKPOINT_INTERVAL`) fire about six times.
- **I2, a long recording.** Four `rezolus record` processes (`v5a`, `v5b`,
  `v5c`, `v6a`), started together against one rezolus agent at a 1 s
  interval, for 4 hours, on a rack guest running
  `2026-11-19-segment-encoding/probe/rack/loadgen.c`. One run on ext4 and
  one on xfs. rezolus is built from main with dendro patched to the
  measurement branch through `[patch.crates-io]`; the recorder path is
  metriken-recorder 0.16 over metriken-storage 0.14.2 over dendro, and both
  metriken crates require dendro `^0.8.1` or `^0.8.3`, so the measurement
  branch takes a release version (0.8.x, at least 0.8.3, without a
  pre-release tag). Record the rezolus commit. Before a run the harness
  moves each arm's archive and the files beside it (`-wal`, `-shm`, `-lock`,
  `<archive>.space-stats`) out of the directory the arms record into. The
  files differ slightly because each recorder polls at its own instants; the
  three v5 files measure that difference.
- **I3, a retained recording.** As I2, with `rezolus hindsight` at its
  default configuration (1 s interval, 15 min duration) except `buffer_dir`
  and `output`. `buffer_dir` is a separate directory per arm on the
  filesystem under test (`<mnt>/v5a`, `<mnt>/v5b`, `<mnt>/v5c`, `<mnt>/v6a`,
  where `<mnt>` is that filesystem's mount; the default is
  `$STATE_DIRECTORY` or `/var/lib/rezolus`, on the guest's root filesystem),
  for 4 hours (16 windows). Each arm's buffer is
  `<buffer_dir>/<tmp>/hindsight.dendro`, where `<tmp>` is a temporary
  directory hindsight creates (`rezolus/src/hindsight/mod.rs`), with `-wal`
  and `-shm` beside it for a v5 arm and `hindsight.dendro.space-stats`
  beside it for `v6a` (a v5 arm writes only a close line, which SIGKILL
  prevents). Before a run the harness copies the previous run's
  `.space-stats` out and empties each `buffer_dir` (SIGKILL leaves the
  previous run's `<tmp>` in place), so it holds one `<tmp>`. `output` is
  `<mnt>/<arm>.snapshot.dendro` per arm; hindsight opens it at start and I3
  never writes it. I3 is ended with SIGKILL after the 4-hour sample, so
  hindsight's capture on SIGTERM (`copy_sources_into_as_copies`, through
  `rezolus/src/dendro_copy.rs`) does not run and the measured build may leave it
  out. hindsight exits with status 1 before the SIGKILL when the agent
  refuses the stream on a reconnect: it logs "can no longer serve
  /metrics/stream", writes a capture through the same function to
  `<mnt>/<arm>.snapshot-<UTC stamp>.dendro`, and removes `<tmp>`. Such a run
  is discarded and repeated. If only `v6a` exits early for another reason
  ("rows could not be recorded", "the hindsight buffer failed", "failed to
  create the hindsight buffer"), the I3 criteria it cannot meet fail for
  that run and go through the reproduction rule above. Any other early exit,
  including a v5 arm's or another failure to start, discards and repeats the
  run. After two discarded runs on one filesystem, the run reports it and
  the I3 verdict waits for the owner.
- **I4, identical content.** From I2's finished `v5a`, on the filesystem
  where it is measured: three fresh byte copies (`cp`), `v5a1`, `v5a2`,
  `v5a3`, which are the three v5 arms; and `v6c`, made by running
  `copy_forward` of `v5a` there. All four are written sequentially in one
  pass, so their layout on disk is comparable; the original `v5a`, written
  over 4 hours, is not used as an arm. `v6c` holds the same segments byte
  for byte. For APFS, `v5a` is copied to the Mac and the four files are made
  there. The 1.28 GB, 9.6-hour recording the two-forms entry measured may be
  added if the owner can supply it; if it is schema 4, it also exercises
  copy-forward from v4.

#### Write

**W1, tick commit.** On I1. A test-support hook times every iteration of
the writer loop, from the return of the wait for a message (with a message
or on a timeout) to the start of the next wait. In v5 the heartbeat
transaction and `checkpoint_passive` run on the writer thread at the top of
that loop, before the message is handled, and when the wait times out the
loop runs them and goes round again (`writer_loop`, `src/writer.rs`); with
ticks every 20 ms most of them run in iterations with no tick. v6 runs its
timer-driven work (a `Beat` commit with no tick to carry it, the periodic
`F_FULLFSYNC`) at the same point in the loop. Work triggered by a commit (an
index, a preallocation, a punch) runs in that commit's iteration. Iterations
that handle a tick are tick iterations; the rest are timer iterations. On
APFS, v6 uses `F_BARRIERFSYNC` (the draft's sync); v6 with plain `fsync` and
with `F_FULLFSYNC` per commit are also run and reported, and used only to
attribute an APFS failure (below). Report per trial the number of `F_FULLFSYNC` calls (v6) and
checkpoints (v5).

- Pass: on APFS, ext4 and xfs, for tick iterations, v6's median and p99 are
  each within T of v5; and the median over trials of the per-trial sum of
  timer-iteration time is within T of v5. (Owner, 2026-12-09: the
  timer-sum condition is replaced by: the median over trials of v6's
  writer busy time per 60 s trial (`busy_ms`) is at most the v5
  reference's, with no T. See "Verdicts".)
- Prediction: the median holds with G1's margins (3.1x faster on APFS, a
  few percent on the guests). The p99 now includes iterations that run a
  seal's punches, an index write or an `F_FULLFSYNC`, which G1's ticks did
  not.
- Fails the gate: v6's median or p99 above the reference plus T on
  any filesystem with plain `fsync` on APFS or `fdatasync` on Linux. Then
  the full writer costs more per tick than SQLite, which G1 did not show.
- Fails on the macOS sync decision instead: v6 fails on APFS with
  `F_BARRIERFSYNC` and passes with `fsync`. W1 then passes on APFS only if the owner accepts the `fsync` fallback and its
  narrower durability claim (FORMAT-v6 §7).

**W2, seal.** On I1. The time to commit one seal batch, after encoding: for
v5 the transaction that inserts the segments and their indexes, records the
clock observation and deletes the covered rows; for v6 the record, its sync
and the punches it triggers. Encoding is identical in both arms and is
excluded; the end-to-end `seal_capped` + `sync` time is reported beside it.
About 78 seals per arm per trial, so the tail statistic is the p90.

- Pass: v6's median and p90 are each within T of v5, on APFS, ext4 and
  xfs.
- Prediction: v6 faster. v5 writes each segment to `-wal`, checkpoints it
  into the file, and deletes rows; v6 writes it once.
- Fails the gate: v6 slower beyond T. Report punch time
  separately so that a slow punch can be told from a slow write.

**W3, finalize and close.** On I2, at the end of the 4 hours, the recorders
stopped one at a time, 2 minutes apart, in a rotated order, so they do not
compete for the disk. Measured: the time from the recorder's stop to the
archive being closed (for v5 `finalize` and `join`, including the reclaim
of at most 2 s; for v6 `finalize`, the closing index and the rebase if it
runs); whether the rebase ran or was skipped, and why; and the rebase's
copy rate in MB/s. The time is measured the same way for all four arms.
The harness records the wall-clock time at which it sends SIGTERM to each
recorder. With `DENDRO_SPACE_STATS=1`, the measurement build (which writes
both formats, selected by `DENDRO_FORMAT`) appends a close line to
`<path>.space-stats` holding the wall-clock time at which the archive's
close returns (v6: after `Closed`, the preallocation release and the final
sync; v5: after `join`). W3's time is the close line's time minus the
SIGTERM time. Both times are Unix time in milliseconds from
`CLOCK_REALTIME` on the guest that runs the recorders; the harness runs
there and writes `<arm> <sigterm_ms>` to its log. A dendro hook cannot see the signal itself, which rezolus
handles (`on_signal`, `rezolus/src/recorder/mod.rs`).

- Pass: on ext4 and xfs, v6's time is within 5 s of the slowest v5 arm's,
  and at most 10 s; the second bound is absolute, not relative to v5. `SealPolicy`'s documentation plans for "on the order of
  ten seconds" between SIGTERM and SIGKILL (`src/seal.rs`).
- Also reported, not a gate: the largest live size the rebase copies within
  its 5 s deadline at the measured rate, beside the size of the 4-hour
  recording and, by linear extrapolation, a 24-hour one. If a 24-hour
  recording would not be rebased at close, the owner decides whether
  finished archives with holes are acceptable for long recordings.
- Prediction: the rebase dominates v6's time, at about the guest's
  sequential write rate.
- Fails on the rebase at close, not on the rest of the format: v6 over 10 s. The rebase
  abandons its copy at its 5 s deadline (FORMAT-v6 §10.6), so a close over
  10 s means the abandon or the work around it does not keep the budget.

#### Read

R1, R3 and R4 run on I4 (`v5a1`, `v5a2`, `v5a3`, `v6c`), warm and cold, on
APFS and ext4; R2 runs on I2's live files on ext4 and xfs. All go through the
`Archive` API, without decoding Parquet.

`v6c` is laid out by copy-forward, with each stream's segments contiguous. A
recording too large to rebase at close keeps the order it was written in.
So R1, R3 and R4 are also run on I2's `v6a` after close, against `v5a`–`v5c`,
reported and not gated, since those files differ slightly in content. They
are also run, reported and not gated, on `vacuum_into` of `v5a1`, so that a
difference due to layout can be told apart from one due to the format.

**R1, open a large finished archive.** `Archive::open` followed by
`read::catalog`. Cold: the cache is dropped before each open. Also
reported: `RezReader::open_recordings` (rezolus's open, which also probes
footers).

- Pass: for `Archive::open` + `read::catalog`, v6 within T of v5, warm and
  (on APFS) cold.
- Prediction: v6 faster. It reads a tail, one index record and a `Closed`
  record, where v5 reads the catalog through B-tree pages (1,034 page misses
  for 8,000 segments in the audit's finding 18).
- Fails the gate: v6 slower beyond T. Open then costs more than SQLite's
  catalog read, and the index record is the wrong shape.

**R2, open a live archive.** On I2's live files while the recorders run
(the 4 h opens happen before W3 stops the recorders),
`Archive::open` + `read::catalog` at 1 h, 2 h and 4 h, 15 opens per arm at
each point, at random instants (so some land during a seal or an index
write). Report per v6 open the bytes and records read after the index, and
the index record's size.

- Pass: at each point, v6's median is within T of v5; and no v6 open reads more after the index than the cadence
  allows (max(16 MiB, 4 × the index's size) and 4,096 records, FORMAT-v6
  §4.3) plus the one record that crossed it. The final record's blob bytes
  (FORMAT-v6 §2.4) are reported separately and are not counted.
- Also reported: the slowest of the 15 opens per arm, as a maximum, with
  n = 15. A slow v6 open that landed during a large seal's write measures
  the backward search of FORMAT-v6 §4.2 step 2.
- Prediction: v6's open time grows only with the index's size (the
  `Segments` section grows with the recording's age), more slowly than
  v5's catalog read.
- Fails the gate: v6 slower than v5 beyond T at any point, or an open that
  reads more than the cadence allows. Either means the index record does not
  bound open. The cadence may be changed once, with the reason recorded,
  before the failure is recorded.

**R3, full scan.** Every segment's bytes through `read_segment_bytes` and
every live row through `live_wal`, for every stream of every source, in
`seq` order. Cold: the cache is dropped once before each scan. Throughput in
MB/s of segment bytes.

- Pass: v6's throughput is within T of v5 (no lower than the v5 reference
  minus T), warm and (on APFS) cold.
- Prediction: v6 higher, more so cold: a segment is one contiguous range
  instead of a chain of 4 KiB overflow pages, and copy-forward lays a
  stream's segments out contiguously.
- Fails the gate: v6 lower beyond T.

**R4, segment fetch.** 1,000 segments drawn without replacement with a fixed
seed, uniformly over all segments of all streams, fetched one at a time by
`read_segment_bytes` from one open handle. Cold: the cache is dropped once
before each trial; each segment is fetched once per trial, so every fetch
reads bytes not yet cached, apart from neighbours read ahead. Per-fetch
latency, median and p99, overall and by segment size in three bands (below
64 KiB, 64 KiB to 1 MiB, above 1 MiB).

- Pass: v6's median and p99 are within T of v5, warm and (on APFS) cold,
  overall and in each band that holds at least 100 fetches.
- Prediction: v6 faster: one `pread` and a CRC against an overflow-chain
  walk.
- Fails the gate: v6 slower beyond T.

**R5, opening a v5 file in a v6 build (reported, not gated).** On I4's
`v5a1`, warm and cold, on APFS and ext4, 15 trials: the time of `Archive::open`
+ `read::catalog`, which copies the file forward into a temporary file
(FORMAT-v6 §14.3), with the open option set to a directory on the measured
filesystem rather than the default temporary directory, which may be a
tmpfs; and the time of `ArchiveMut::open` of
a fresh byte copy of `v5a1`, which converts it in place. Reported with the
copy rate in MB/s of source bytes, the temporary space used, and R1's v5
open time beside them. Also reported: Q1's queries on `v5a1` through the v6
open path, as metriken-storage reads it (its reopen per table, which the
conversion cache of FORMAT-v6 §14.3 serves after the first copy), against
the same queries on `v5a1` with the v5 code, with the number of conversions
the run made (a test-support counter; expected 1). Not gated: v5 has no
conversion to compare with. It measures the cost a user pays on the first
read open of an old recording in a process and on the first writing open of
one; the owner decides whether it is acceptable.

- Prediction: about the filesystem's sequential copy rate, so seconds for
  I4's recording.

#### Query

On I4, warm, on APFS and ext4, through rezolus's own path:
`RezReader::open_recordings(path, BufferPool::new(n))`, with `n` the value
`default_cache_size_bytes()` (`rezolus/src/viewer/state.rs`) returns on that
host, recorded; then `query_range` per query. A fresh open per trial.

The queries are the ones the viewer sends for the 17 built-in rezolus
sections, enumerated the way
`every_dashboard_and_template_query_answers_on_a_dendro_archive` does
(`rezolus/src/viewer/dashboard_queries_test.rs`): build the template context
from `embedded_dashboard_template()` with no service and no category, render
each built-in section against the recording, and collect each plot's query
and the forms the viewer sends (`histogram_quantiles(...)`,
`histogram_heatmap(...)`). Service templates and the inference-library
category are left out. Each query runs over the recording's whole span at a
step of the recording's own interval (1 s), which is what the viewer asks
for over the whole range (`rezolus/src/viewer/assets/lib/data.js`). The
benchmark copies that test's loop; the test itself builds a 30-tick
fixture, and also renders named-service and inference-library contexts,
which this benchmark leaves out. The 17 sections are the embedded
template's 16 and the Query Explorer, which renders an empty view and sends
no query; a section that renders no plot on the recording (GPU on a host
without one, say) has no queries either. Sections with no queries are listed
and not timed. Cgroup queries are sent as the viewer sends them with no cgroup
selected (`substituteCgroupPattern` and its caller in
`rezolus/src/viewer/assets/lib/data.js`): `name!~"__SELECTED_CGROUPS__"`
is removed from the selector, which leaves the aggregate over every cgroup,
and a query that still holds the placeholder (a per-cgroup plot) is not
sent. The cgroup selector's discovery queries, which the page sends when
the section opens
(`rezolus/src/viewer/assets/lib/features/cgroup_discovery.js`), are not
timed. Record the query list
with the results.

**Q1, the section queries.** Time to answer every query of one section, per
section that has queries, and the total over all of them. Each section's
queries are timed in full, as the viewer sends them when that section
opens; unlike the test's loop (its `seen` set), a query that two sections
share is timed in both.

- Pass: v6's total is within T of v5, where T is the larger of the floor
  and 5% of the reference; and each section is within its own T.
- Why 5% here and 3% elsewhere: these times are mostly metriken-query
  decoding Parquet and computing, which do not change, so the container's
  share of the total is small. Q checks that real queries do not get
  slower; a difference above 5% would have to come from the container.
- Prediction: equal within T.
- Fails the gate: the total slower beyond T.

**Q2, a histogram query.**
`histogram_quantiles([0.5, 0.9, 0.99, 0.999], scheduler_runqueue_latency)`
over the whole recording at a 1 s step. Same rule as Q1, on its own time.

#### Space

"Bytes on disk" is allocated bytes, `st_blocks` × 512, summed over every
file the archive is: for v5 the archive, `-wal` and `-shm` (the `-lock` file
is empty); for v6 the archive. Apparent size (`st_size`) is reported beside
it. A "growth rate" is the least-squares slope of allocated bytes against
time over the samples in the stated window.

**S1, finished.** On I4, `v6c` against `v5a1`–`v5a3`, on ext4, xfs and
APFS. On I2 after the recorders stop, `v6a` against `v5a`–`v5c`, on ext4 and
xfs.

- Pass: `v6c` allocated is within 0 bytes of v5 (no greater than the v5
  reference); `v6a` allocated is within the floor of v5; and `v6c`'s
  apparent size is within one filesystem block of its own allocated size, an
  absolute bound.
- Also reported: whether `v6a`'s rebase ran at close (W3), and its apparent
  size against its allocated size.
- Prediction: v6 smaller, by SQLite's page slack and freelist.
- Fails the gate: `v6c` larger than the v5 reference, or `v6c` with
  holes.

**S2, while live.** On I2 (and on I3 for S3), every 10 minutes from 30 minutes to 4 hours,
each file's allocated bytes and `v6a`'s `space_stats` (FORMAT-v6 §10.7).
`space_stats` is the writer's state inside the `rezolus record` process. So
when the environment variable `DENDRO_SPACE_STATS=1` is set, the measured
writer, at a step boundary as FORMAT-v6 §10.7 defines it, appends one JSON
line to `<path>.space-stats` every 10 minutes and once at close. Each line
holds the wall-clock time, the §10.7 fields and the newest tick's row
timestamp. The close line adds the rebase outcome and
reason, the rebase's live bytes, the bytes it copied and its duration (W3).
A v5 arm writes no periodic lines; its close line holds only the
wall-clock time and the format.
`v6a`'s allocated bytes and B at a sample come from the same line; the v5
files are measured when that line is written. This is instrumentation
for Gate 2, not part of the format.

- The bound. v6 may hold more than v5 by the preallocation chunk (16 MiB),
  the punch granularity (1 MiB), the records live only for their rows, the
  records awaiting an index, and the partial blocks at the ends of punched
  runs. So B = 17 MiB + `wal_record_bytes` + `awaiting_index_bytes` + the
  dead bytes not yet punched, all from `v6a`'s `space_stats` at the sample.
- Pass, all five:
  - at every sample, `v6a` allocated is within the floor plus B of v5;
  - at every sample, the refused-punch count is zero (ext4 and xfs
    support punching), and `punchable_bytes` is at most 4 MiB plus
    `last_commit_punchable_increase` (both FORMAT-v6 §10.7; §4.3 writes an
    index when `punchable_bytes` reaches 4 MiB, and §10.3 punches every
    whole dead block after each index), so B cannot grow by not reclaiming;
  - at every sample, `v6a` allocated is at most L + 17 MiB + that limit +
    two filesystem blocks per live record, where L is the sum of the live records' lengths computed by the
    correctness checker from the catalog, independently of `space_stats`;
  - at every sample, the newest tick's timestamp minus
    `oldest_wal_record_ts` is at most `max_age` + 60 s (360 s), both in row
    time, so the records live for their rows are bounded as §10.2 says;
  - over the last 2 hours, `v6a`'s growth rate is within the floor plus 5%
    of the reference of v5's rate.
- Also reported: each term of B at every sample. The dead bytes not yet
  punched include about two partial blocks per live seal record, which grows
  with the recording; if that term exceeds 5% of allocated bytes, report it
  as a finding about the layout (live records could be padded to block
  boundaries).
- Prediction: v6 holds v5's bytes plus about 17 MiB and the last 300 s of
  ticks, and grows at v5's rate. Apparent size grows at the write rate.
- Fails the gate: v6's growth rate above the allowance, or a term of
  B above its limit. Dead records are then not being reclaimed as fast as they
  die, and the live file grows without a bound that v5 has.

**S3, after retention.** On I3, every 10 minutes from 1 hour (4 windows) to
4 hours. The measured build leaves the rolling rebase (FORMAT-v6 §10.6) out, so
apparent size grows for the whole run; report it.

(2026-12-07) The rebase while writing is now built, ahead of this scope
(owner decision; FORMAT-v6 §10.6). On a build that has it, `v6a` rebases
once its apparent size passes max(1 GiB, 16 × live bytes), so apparent
and allocated size drop at each rebase; `rebases` and the
`"rebase_trigger"` lines of `DENDRO_SPACE_STATS` show when. To measure
punching alone, run S3 on a build without it, or read only the samples
before the first rebase.

- Pass: at every sample, `v6a` allocated is within the floor plus B of v5,
  with B as in S2 from `v6a`'s `DENDRO_SPACE_STATS` line; and `v6a`'s growth
  from 2 h to 4 h, as a fraction of its 2 h value, is within 2 percentage
  points of the v5 reference's growth.
- Prediction: bounded, as G2 found with a synthetic workload.
- Fails the gate: `v6a`'s growth beyond that. Retention by punching then
  does not bound a real rolling buffer.

#### Passing Gate 2

Gate 2 passes when every criterion above passes on every platform it names,
after Gate 1 and the correctness checks. Three criteria name a sub-decision
that their failure points at instead of the rest of the format: W1 on APFS
(the macOS sync), W3 (the rebase at close) and R2 (the index cadence, after
one change). For those, the result says which decision failed, and the
criterion passes only once the owner accepts the named alternative and,
where the alternative changes a measured path, its own run passes. Any
other failure is a defect in v6, recorded here with its mechanism. v6 ships
in rezolus 6.0.0 only once the criterion passes after a fix, or the owner
accepts the measured difference in writing here.

The implementation may tune, once each and with the reason recorded, the
index cadence, the punch threshold and the preallocation release at close.
It may not change a threshold above.

### Gate 2 results (2026-12-09)

Gate 2 was run on ext4 and xfs only (owner, 2026-12-08). Verdicts below are
for those two filesystems.

**APFS was not gated.** A laptop is not a controlled host for timing, so the
owner decided on 2026-12-08 that Gate 2 runs on EC2 only and that APFS gets
more test time only where it showed a problem. The APFS runs made before
that decision (I1 set 1 and I4 set 1, on the Apple M4 Max the probe used,
macOS 27.2.1) are not used for any verdict. Two things they found are kept.
The I4 set found the S1 hole described below; it comes from how a copy
writes its index, not from APFS, and it was measured again and fixed on
Linux. Correctness checks 1 and 2 held on APFS. The W1 question for macOS,
whether a v6 commit should sync with `F_BARRIERFSYNC`, `fsync` or
`F_FULLFSYNC`, is left open: it needs a controlled macOS host, and no defect
is filed for APFS tick cost. A second APFS I1 set was stopped before it
finished; its partial output is not data.

**What ran.** SystemsLab, the iop instance, context
01a257be-1fa9-708d-3015-98a670aa2347, tag `ec2-c7i-xlarge` (4 vCPU, 7.6
GiB, Debian 13, kernel 6.12.111+deb13-cloud-amd64). Each job makes the
filesystem under test fresh on a 24 GiB loop device with `--direct-io=on`,
backed by a file on the root EBS volume under `/var/tmp` (`/tmp` on these
hosts is a 3.9 GiB tmpfs). The harness is in
[`gate2/`](2026-11-18-single-file-log-container/gate2/README.md):
`linux-run.sh <mode>`, run by `gate2-run.toml`, `gate2-run-i4.toml`,
`gate2-run-i4-split.toml` and `gate2-run-i4src.toml`, from binaries that
`gate2-build.toml` builds once per commit. Every job records the dendro
commit of its tarball, the v5 commit and the rezolus commit in
`commit.txt`. The rule (reference, floor, T, placebo) is applied by
`analyze.py`; W3, S1 on I2, S2 and S3 by `analyze_live.py`. Both read only
the `RESULT` lines of a job's `run.log`.

- The v5 arm is dendro 3dc5c1b, whose `src/` is identical to 0.8.4-alpha.0
  at fd5f378. There is no `DENDRO_FORMAT` switch on `main`, so instead of a
  measurement branch both versions are linked into one bench binary
  (`gate2bench`, crates `dendro5` and `dendro6`), and rezolus 34b1e426 is
  built twice (`rezolus-v5`, `rezolus-v6`) with `[patch.crates-io]`, with
  LTO off, 16 codegen units and no debuginfo for both (disk and build time
  on the hosts). `v5.patch` and `v6.patch` add the measurement hooks only.
- The v6 library measured: for I1 sets 1 and 2 and for I2, `main` at
  e2be0d5 (the library source at 925073e, 29e9902 and af28b3b is identical
  to it; those commits change the harness only). For I1 set 3, bdd8f30,
  which adds the first fix below. For S1, I3 and the 4-hour I4 sets,
  78fd58e, which adds both; the 1-hour I4 sets, on which Q1 and Q2 are
  judged, used e2be0d5 (binaries of 29e9902). The fixes change only how a
  copy writes its index and what a close writes after a session that
  appended nothing. Neither is on the path of a tick or a seal; the first
  also applies to the copy every rebase makes, and I2's rebase at close
  ran without it (S1 on I2). The branch's later library change, e4f8b44,
  sets the copy flag on `serialize` and on `open_bytes`, both in memory
  and on no measured path, and adds a condition evaluated at every close
  that changes what it writes only after a failed write, which no run had.

**Defects found and fixed.**

- S1, a hole in every copy. The I4 sets on APFS, ext4 and xfs found
  `v6c`, the `copy_forward` of the 1-hour recording (43,274,240 bytes in
  v5), with apparent size 42,368,912 and allocated 41,549,824: 819,088
  bytes over, against the one-block bound (4,096). The copy committed more
  than 16 MiB, so §4.3's cadence wrote an `Index` part way; the closing
  `Index` made it dead, and the writer punched it. The same applied to
  every copy the library makes: the conversion by `Archive::open`,
  `ArchiveMut::open` and `Writer::open`, `snapshot_into`, and the rebase.
  58de78f adds `LogWriter::index_at_close_only`, set on those copies, so
  they write their `Index` only at close (FORMAT-v6.md §4.3). Test:
  `v6::tests::a_copy_writes_its_index_only_at_close`; with the check in
  `index_due` removed it fails (an `Index` after the 17th commit).
- The in-place conversion still left the same hole after 58de78f
  (s1 set 1, experiments 01a25842-25cc-71a6-c503-3cabaa76336f ext4 and
  01a25842-2752-7181-0cb4-e706a9bf4050 xfs: `v6i` apparent 42,368,976,
  allocated 41,549,824). The copy itself no longer had it. `ArchiveMut`
  then opened the converted file for writing and, on drop, closed it: a
  close always wrote an `Index` and `Closed`, which made the conversion's
  `Index` dead, and it was punched. 78fd58e makes a close write no
  record when the handle opened a file that ended in `Closed` and added
  no record (FORMAT-v6.md §4.4); it still releases the preallocation and
  runs the full sync. Test:
  `v6::tests::a_session_that_appends_nothing_leaves_a_closed_file_as_it_was`;
  with the check removed it fails at the byte comparison. Through the
  library's entry points:
  `v6::tests::a_snapshot_and_serialize_of_more_than_16_mib_write_one_closing_index`
  fails with the flag removed from `snapshot_into` and `serialize`; and
  `tests/convert.rs` `a_conversion_leaves_no_hole` (ignored by default; it
  needs `tools/old-format-helper`) fails with the `closed_at_open` check
  removed. No in-tree test reaches the flag at the conversion call sites:
  the helper writes rows of about 20 bytes, and a conversion copy commits
  in batches of up to 64 MiB, so a v5 file large enough to pass the index
  cadence is impractical to make in a test. The `s1` runs on Linux cover
  those sites. The flag on the rebase's copy is tested through
  `ArchiveMut::rebase` by
  `v6::tests::a_rebase_of_more_than_16_mib_writes_one_index`, which fails
  with the flag cleared in `create_rebase`.
  `v6::tests::a_close_after_a_failed_commit_on_a_closed_file_truncates_it`
  checks that a commit that failed on a closed file, with its truncate
  failing too, is gone after close and the file is byte for byte as it
  was. It stops preallocation first (a test hook), because releasing the
  commit's preallocation at close also truncates past the end of the log
  and would remove the bytes without the truncate in `close_in_place`; it
  fails with the truncate in `close_in_place`
  removed, and with the close writing a new `Index` and `Closed` there.
  `v6::tests::a_rebased_handle_writes_indexes_at_the_usual_cadence` fails
  with the flag left set by `finish_rebase`. Both entries are in
  CHANGELOG.md under `[Unreleased]`.
- After both fixes (s1 set 2 at 78fd58e, experiments
  01a25853-b8b1-7181-8ede-2a4323aac271 ext4 and
  01a25853-b95f-71c3-dbe4-cd39da6ed432 xfs), on both filesystems `v6c` and
  `v6i` each have apparent 41,544,664 and allocated 41,545,728, and each
  passes correctness check 1 against `v5a1` (1,452 fingerprint lines,
  equal).

**Harness faults found during the runs.**

- I3 took no samples. hindsight creates its buffer in
  `<buffer_dir>/.tmpXXXXXX`, and the harness looked for it with
  `<buffer_dir>/*/`, which does not match a name that starts with a dot.
  The six I3 runs submitted first (sets 1 to 3 on ext4 and xfs) were
  cancelled about 2 hours in; 3daccd0 fixes the glob, and I3 was run again
  as sets 4 and 5.
- The first I4 sets used a 1-hour v5 recording as input, so that I4 could
  run before I2 finished. The gate names I2's 4-hour `v5a`; I2 does not keep
  its files, so a 4-hour `rezolus record` with the v5 build was made for it
  (mode `i4src`, experiment 01a25837-6993-7149-76bd-1a3a9f8767d4) under
  the same load as I2. The verdicts on R1, R3, R4 and S1 on I4 are from
  that input, and R5 is reported from it. Q1 and Q2 are judged on the
  1-hour sets, because the query processes ran out of memory on the
  4-hour input (below); the 1-hour sets are reported beside the rest. The
  4-hour input compresses to 111,788,838 bytes, above the SystemsLab
  server's upload limit, so it was uploaded in two parts and joined on the
  host by `gate2-run-i4-split.toml`. Four I4 runs submitted before the
  upload was found to have failed were cancelled before they ran.
- On the 4-hour input, `gate2query-v5` and `gate2query-v6` both run out of
  memory in the `/cgroups` section, at the same query, on the 7.6 GiB
  hosts: the `answers` check stopped after 350 of the queries in each
  format, and every Q1 process after the 12th section. Q1's total and Q2
  were therefore not measured on that input (see I4). The `answers` line
  of these runs reports `equal=true` for the 350 answers both processes
  printed before they stopped; the harness now also records each
  process's exit status and `complete=`.
- The server lost the host of several I4 jobs and ran them again from the
  start: ext4 set 1 (01a25916-4112-7168-6886-104422a54511) after reaching
  cold R5, and again later; ext4 set 2
  (01a25916-41b3-7171-4c7d-5fa5371212e3) twice at the `answers` step.
  Those two were cancelled. Guessing that the OOM killer had chosen the
  SystemsLab agent, dcd5935 runs the query binaries with `oom_score_adj`
  1000, and both sets were submitted again with it (ext4 set 1
  01a25977-6b45-717b-8231-e04716876334, ext4 set 2
  01a2596e-7216-713e-db87-b5fbb40bf8bd). Both lost their hosts again: ext4
  set 1 during Q1, with the query processes already set as the OOM
  killer's first choice, and ext4 set 2 during cold R1, with no query
  process running. The cause of the losses is not known. Every `RESULT`
  line a run prints reaches the job log as it is printed, so a lost run's
  results up to the loss are kept; ext4 set 2's I4 figures come from that
  log of its run 0.

#### W1 and W2 (I1)

`gate2bench tick --trials 15 --arms v5a,v5b,v5c,v6a`, mode `i1`, 3,000
timed ticks per trial and arm after 200 warm-up ticks, one tick per 20 ms,
the starting arm rotated each trial. Sets 1 and 2 are the gate's two sets
(binaries of 925073e); set 3 is a third set run for the timer-work counts
below (binaries of bdd8f30, which also count where each heartbeat and timer
sync ran). Medians over 15 trials; times in ms.

| fs, set | experiment | host | tick median v5 ref / v6 (T) | tick p99 v5 / v6 | timer sum v5 / v6 (T) | seal median v5 / v6 | seal p90 v5 / v6 |
|---|---|---|---|---|---|---|---|
| ext4, 1 | 01a257dd-00d3-715a-c6e2-79228334a42f | ip-172-31-1-179 | 7.29 / 10.62 (0.22) FAIL | 21.13 / 12.08 | 53.1 / 145.3 (4.4) FAIL | 320.2 / 13.8 | 468.4 / 24.1 |
| ext4, 2 | 01a257dd-0277-71e6-d1b8-34066c5c4f34 | ip-172-31-3-13 | 10.08 / 10.10 (0.30) pass | 22.04 / 12.02 | 52.2 / 145.3 (8.6) FAIL | 252.4 / 13.4 | 424.3 / 23.4 |
| ext4, 3 | 01a25842-26b9-7171-616d-b2f5ade40bdf | ip-172-31-5-230 | 8.54 / 10.72 (0.49) FAIL | 22.41 / 13.36 | 55.7 / 139.5 (8.1) FAIL | 300.8 / 14.0 | 462.5 / 24.4 |
| xfs, 1 | 01a257dd-03ad-7167-2a87-d98d9a40c92c | ip-172-31-6-141 | 9.50 / 9.42 (0.29) pass | 22.10 / 10.84 | 52.3 / 136.4 (2.7) FAIL | 255.2 / 12.3 | 421.6 / 21.4 |
| xfs, 2 | 01a257dd-04e7-719d-d54e-741f22c268d6 | ip-172-31-15-198 | 6.76 / 10.12 (0.20) FAIL | 21.04 / 11.96 | 58.6 / 136.3 (3.2) FAIL | 324.0 / 12.8 | 470.7 / 21.3 |
| xfs, 3 | 01a25842-27f4-71ff-4397-ddc954cafb6b | ip-172-31-11-168 | 8.81 / 9.98 (0.26) FAIL | 21.48 / 11.50 | 46.7 / 136.9 (5.9) FAIL | 285.4 / 12.8 | 457.9 / 21.3 |

T for the p99 and the seal statistics is 3% to 4.6% of the v5 figure,
and v6 is 40% to 96% below v5 in every set, so those pass in every set.
v6 punched 80 times per trial, 8.3 to 12.5 ms in total. Every arm ran 6
timer syncs per trial (v5 checkpoints, v6 full syncs). End-to-end
`seal_capped` + `sync`, median: v5 276 to 343 ms, v6 27 to 30 ms. Placebo
failures: 1 of 5 comparisons in xfs set 1, 2 of 5 in xfs set 3, none in
the other sets.

- **W2: pass** on ext4 and xfs. v6's seal commit is about 95% faster, as
  predicted.
- **W1 tick p99: pass** on ext4 and xfs.
- **W1 tick median: pass on ext4 and xfs under the reproduction rule**,
  which takes sets 1 and 2: each filesystem failed in one of them and
  passed in the other. The third set failed on both, so the median failed
  in two of three sets on each filesystem. The rule is applied as written,
  but the failures are not noise, and the mechanism is below.
- **W1 timer sum: fails** in every set on both filesystems, by 2.3x to
  2.9x, for the cause below, which is in the criterion: v6 runs about 90%
  of its timer work in iterations that handle no message, and v5 about
  40%, and per timer iteration the two cost about the same. The criterion
  as defined does not measure the cost of the timer work; on 2026-12-09
  the owner replaced it with the writer's busy time per trial (see
  "Verdicts").

**The tick median.** v6's per-trial tick median was 8.8 to 11.2 ms in 87
of the 90 I1 trials of sets 1 to 3; the other three were 6.5 ms (xfs set
2) and 7.9 and 8.1 ms (ext4 set 2), which this run does not explain. v5's
moved between about 5 and 11 ms, both between hosts and between trials on
one host: on ext4 set 1 and xfs set 2 the three v5 arms ran at 6.3 to
9.9 ms, below 8 ms in most trials, and on the other I1 hosts mostly at 9
to 11 ms, level with v6; on the `i1diag` host `v5a` ran from 5.2 to 9.6 ms
across 8 trials, and on the first `i1sync` ext4 host from 10.0 to 6.1 ms
across 4. What sets v5's level was not identified. The `i1sync` mode
measured, on six more hosts (experiments
01a2587f-09ff-71da-b725-234b6b979bb2, -0abf-7124-f018-4886ac3d5a1f,
-0b7c-71f7-e126-e15d1a24e598 on ext4, -0c3c-716a-80eb-89b48268af3a,
-0cf5-71fb-4fb2-08919e7089e9, -0db7-7187-4c01-42ad8324743a on xfs; three
repeats each), the time of an `O_DSYNC` write of 51,200 bytes, one tick's
size, by `dd`, beside 4 trials of `v5a` and `v6a` ticks on the same
filesystem:

| case | ext4, µs per write | xfs, µs per write |
|---|---|---|
| append, extending the file | 7,790 to 9,710 | 5,861 to 8,160 |
| overwrite in place | 2,963 to 4,495 | 4,001 to 4,511 |
| append into a `FALLOC_FL_KEEP_SIZE` preallocation | 9,311 to 9,797 | 6,693 to 8,235 |

Measured: a synced write that extends the file costs more than one that
overwrites blocks already written, on every host: by the median of the
three repeats, 2.20x to 2.23x on ext4 and 1.76x to 1.84x on xfs; and
preallocating with
`FALLOC_FL_KEEP_SIZE` does not lower it. Inferred, not measured: the
difference is `fdatasync` committing the new size (and, into a
preallocation, the conversion of unwritten extents) through the journal;
v6, which appends every commit and preallocates with
`FALLOC_FL_KEEP_SIZE` (`sys.rs`), pays the extending cost on every tick,
which puts its usual tick median (8.8 to 11.3 ms on the `i1sync` hosts)
at that cost plus about 1.5 ms; and v5's fast level (6.0 to 6.4 ms on the
xfs set 2 `i1sync` host) is about the overwrite cost plus 2 ms, which
would fit SQLite writing `-wal` over blocks it wrote before. The overwrite
cost was the same on hosts where v5 was fast and where it was slow. It is
not v6's sync marker or its preallocation: in `i1diag` (experiment
01a2580f-4d1f-717a-cf0b-a43e22b11987, ext4, 8 trials) the arms without
them ran at 9.8 to 10.6 ms, and `v6a` at 9.0 to 10.5 ms.

For v6 to commit at the overwrite cost, a commit would have to write into
blocks already written and already inside the file's size, so the file
would be longer than its log. FORMAT-v6 §8.1 now treats bytes past the end
of the log as a torn tail and truncates them, so this is a format change.
It is listed as a defect to file, with these measurements, and not made
here. The owner decided on 2026-12-09 to make it as a follow-up to Gate 2.

**The timer sum.** The previous attempt's explanation was that v5's
300 ms seals absorb its timer work into tick iterations. The set 3 counts
test it. In every trial both formats ran 12 heartbeats and 6 timer syncs.
Per trial, averaged over 15 trials (45 for v5):

| fs | arm | heartbeats in timer iterations / elsewhere | timer syncs in timer iterations / elsewhere | timer iterations | busy s per 60 s trial |
|---|---|---|---|---|---|
| ext4 | v5 | 5.1 / 6.9 | 2.1 / 3.9 | 7.1 | 45 to 50 |
| ext4 | v6 | 10.2 / 1.8 | 5.5 / 0.5 | 15.7 | 32 to 34 |
| xfs | v5 | 5.0 / 7.0 | 2.2 / 3.8 | 7.1 | 44 to 47 |
| xfs | v6 | 11.0 / 1.0 | 6.0 / 0.0 | 17.0 | 27 to 32 |

"Elsewhere" is tick, seal and `other` iterations (`other` is the `sync`
barrier that follows each seal). v5's heartbeats elsewhere ran in tick and
`other` iterations in about equal numbers, and in a seal iteration at most
twice a trial; v6's ran in tick and seal iterations (per trial, ext4 1.5
and 0.3, xfs 0.5 and 0.5) and never in `other`. The explanation holds in
its cause and is incomplete in where the work lands. A deadline that
passes while the writer is busy is taken at the top of the next iteration,
and that iteration is a timer iteration only if no message is waiting. v5
is busy for 44 to 50 s of each 60 s trial (its seals take 250 to 320 ms
each, with the ticks queued behind them), so a message is usually waiting;
v6 is busy for 27 to 34 s, so it usually is not. The criterion sums the
timer iterations, which hold about 40% of v5's timer work and about 90% of
v6's, so it does not measure what it intends: the cost of the timer work.
Per timer iteration the two cost about the same: the per-trial median
timer iteration, over all three sets, has a median of 7.8 ms in v5 and 8.4
ms in v6 (each is a commit and a sync). The busy time per trial, which
counts tick, timer and seal iterations (`busy_ms`; the hook times `other`
iterations, the `sync` after a seal, but the bench prints only their
count), is about 30% lower in v6. A replacement (the busy time,
or the timer work timed wherever it runs) was for the owner to choose; the
criterion is reported as defined. The owner chose the busy time on
2026-12-09 (see "Verdicts").

#### Correctness before measuring

Check 1 is `gate2bench fingerprint` on the v5 file (v5 crate) and on its
copy (v6 crate): one line per source (labels, metadata, clock anchor,
`complete`), per clock observation set, per segment (catalog fields, length,
an FNV-1a hash of its bytes and of its index), per live row and per caller
row, compared line by line by the run script. Check 2 is `gate2query-v5
answers` and `gate2query-v6 answers` on the same pair, every Q1 and Q2
query, compared byte for byte.

| input | experiment(s) | `v6c` (`copy_forward`) | `v6i` (in place) | answers |
|---|---|---|---|---|
| I4, 1 h, ext4 sets 1 and 2, xfs sets 1 and 2 | 01a25818-096d-7144-361e-b8daf74aabd2, 01a25818-0a22-711f-8d69-1e3cb7d12fbb, 01a25818-0ae5-7108-80c0-9911dcb3296c, 01a25818-0ba8-711f-3cbd-8fc7b8008654 | 1,452 / 1,452 lines equal | 1,452 / 1,452 lines equal | 519 queries equal |
| I4, 1 h, `s1` set 2, ext4 and xfs | 01a25853-b8b1-7181-8ede-2a4323aac271, 01a25853-b95f-71c3-dbe4-cd39da6ed432 | equal | equal | not run |
| I4, 4 h, xfs sets 1 and 2, ext4 set 2 | 01a25916-42ac-7164-b536-e6313b7bb65f, 01a25916-4356-711d-a38e-905a0745b419, 01a2596e-7216-713e-db87-b5fbb40bf8bd | 5,507 / 5,507 lines equal | 5,507 / 5,507 lines equal | 350 of 519 distinct queries equal; the other 169 not compared (both query processes ran out of memory) |

Check 1 held on every input and filesystem. Check 2 held on every query
of the 1-hour input, and on the 4-hour input for the 350 of 519 distinct
queries both query processes answered before they ran out of memory; the
other 169 were not compared. The criteria below count on that basis.

#### R1, R3, R4, R5, Q1, Q2 and S1 (I4)

Mode `i4`, `gate2-run-i4-split.toml`: the 4-hour v5 recording (164,470,784
bytes, 5,505 segments, `i4src` experiment
01a25837-6993-7149-76bd-1a3a9f8767d4) as `v5a1`, `v5a2` and `v5a3` (byte
copies) and `v6c` (`rewrite::copy_forward` of it), 15 trials per arm,
interleaved with the starting arm rotated. Library 78fd58e (binaries of
78fd58e). The harness is that of 78fd58e for xfs sets 1 and 2 and of
dcd5935 for ext4 set 2, which differs only in running the query binaries
as the OOM killer's first choice. ext4 has one set: its host was lost
during cold R1, so its figures are the warm ones, from the job log (see
the harness faults). ext4 set 1's host was lost three times; the job log
keeps only the current run, and the rerun, cancelled after its correctness
check 1 (5,507 / 5,507 lines equal), left nothing more. Under the
reproduction rule a criterion fails only if it fails in both sets, so one
set in which every comparison passes gives a pass. `python3 -I
gate2/analyze.py run.log`; for ext4 set 2, `run-warm.log`, its job log's
`RESULT` lines up to the start of cold R1 (the cold R1 lines that ran
before the loss have n=2 and are not used).

| fs, set | experiment | host |
|---|---|---|
| ext4, 2 | 01a2596e-7216-713e-db87-b5fbb40bf8bd (run 0; warm only) | ip-172-31-12-195 |
| xfs, 1 | 01a25916-42ac-7164-b536-e6313b7bb65f | ip-172-31-5-254 |
| xfs, 2 | 01a25916-4356-711d-a38e-905a0745b419 | ip-172-31-6-73 |

Cold here is `drop_caches` in an EC2 guest, which the gate reports for
Linux and gates only on APFS; warm decides. Figures are v5 reference /
v6 (T); every comparison, warm and cold, passed in every set (6 on
ext4, 24 in each xfs set, counting R4's small band):

| statistic | ext4, 2 | xfs, 1 | xfs, 2 |
|---|---|---|---|
| R1 warm, ms | 16.0 / 3.20 (1.32) | 19.0 / 4.03 (1.24) | 16.0 / 3.21 (1.02) |
| R1 cold, ms | - | 3,577 / 11.0 (107) | 3,390 / 10.3 (208) |
| R3 warm, MB/s | 1,896 / 3,344 (56.9) | 1,678 / 2,897 (50.3) | 1,920 / 3,261 (57.6) |
| R3 cold, MB/s | - | 8.70 / 168 (0.26) | 9.10 / 172 (0.27) |
| R4 warm median, µs | 9.10 / 5.20 (0.27) | 10.2 / 6.30 (0.31) | 9.00 / 5.50 (0.27) |
| R4 warm p99, µs | 56.6 / 39.8 (3.20) | 67.0 / 51.7 (3.20) | 57.1 / 42.2 (1.71) |
| R4 cold median, µs | - | 3,047 / 954 (91.4) | 3,115 / 962 (93.5) |
| R4 cold p99, µs | - | 44,610 / 1,730 (1,340) | 45,340 / 1,772 (1,360) |

R4's bands: no sampled segment of this recording is above 1 MiB, and the
64 KiB to 1 MiB band held 46 of the 1,000 fetches, under the 100 the gate
needs, so the overall figures and the band below 64 KiB gate; both
passed.

- **R1: pass** on ext4 and xfs, warm (and cold, reported). v6's open reads
  the tail, one `Index` of about 1.12 MB and `Closed`; v5's reads the
  catalog's B-tree pages.
- **R3: pass** on ext4 and xfs; v6's warm scan is 70% to 76% faster.
- **R4: pass** on ext4 and xfs, overall and in the small band.
- **Q1: pass** on ext4 and xfs, from the 1-hour sets. On the 4-hour input
  the query process, in both formats, ran out of memory in the `/cgroups`
  section (the 7.6 GiB host, `cache_bytes` 1,021,041,664), so `/cgroups`,
  `/rezolus` and the total were not measured; the 12 sections before
  `/cgroups` were on xfs, and each passed in both sets (v6 -13.3% to +3.2%
  against v5); ext4 set 2's host was lost before Q1, and set 1's during
  it. In the four 1-hour sets all 14 sections and the total passed (total
  -0.9% to -0.3%).
- **Q2: pass** on ext4 and xfs, from the 1-hour sets (v6 -0.7% to 0.0%
  against v5). On the 4-hour input it runs after Q1 in the same process
  and was not reached.
- **S1 on I4: pass** on ext4 and xfs. `v6c` allocated 156,352,512 bytes
  in all three sets, against a v5 reference of 164,470,784 (4.9% smaller), and
  its apparent size, 156,348,440, is 4,072 bytes below its allocated size:
  no hole.
- **R5 (reported):**

| fs, set | open (copy forward), warm: s, MB/s | cold | in place, warm: s, MB/s | cold |
|---|---|---|---|---|
| ext4, 2 | 0.417, 394.6 | not run | 1.901, 86.5 | not run |
| xfs, 1 | 0.434, 379.0 | 16.874, 9.7 | 1.397, 117.7 | 17.378, 9.5 |
| xfs, 2 | 0.390, 421.6 | 17.439, 9.4 | 1.371, 120.0 | 17.979, 9.1 |

  Medians over 15 trials. The converted file is 156,352,512 bytes
  allocated in every case.

  Converting the 4-hour recording costs a reader 0.39 to 0.43 s warm, at
  380 to 420 MB/s of source bytes, and about 17 s cold, at about 9 MB/s;
  converting it in place costs 1.4 to 1.9 s warm. R1's v5 open of the
  same file is 16 to 19 ms warm and 3.4 to 3.6 s cold. Not run: Q1
  through the v6 open path with its conversion count, R1, R3 and R4 on
  `vacuum_into` of `v5a1`, and `RezReader::open_recordings` in R1.

The 1-hour sets (input `i4src-1h-ext4-set1.tar.zst`, binaries of 29e9902,
before both fixes; experiments 01a25818-096d-7144-361e-b8daf74aabd2,
-0a22-711f-8d69-1e3cb7d12fbb on ext4, -0ae5-7108-80c0-9911dcb3296c,
-0ba8-711f-3cbd-8fc7b8008654 on xfs) made 28 comparisons each with no
failure; they found the S1 hole (`v6c` apparent 42,368,912, allocated
41,549,824), which both fixes removed.

#### R2, W3, S1 on I2 and S2 (I2)

Mode `i2`: four `rezolus record` processes (`v5a`, `v5b`, `v5c` with
`rezolus-v5`, `v6a` with `rezolus-v6`) against one rezolus agent with
per-task CPU attribution, at a 1 s interval for 4 hours, with
`DENDRO_SPACE_STATS=1`, beside `loadgen` (100 threads/s of 5 ms and 5
jobs/s of 50 ms). Library e2be0d5 for sets 1 and 2 (binaries of
264c2396); set 3 at e2be0d5 too (binaries of 29e9902), which adds the
live-record count that S2's third condition needs.

| fs, set | experiment | host |
|---|---|---|
| ext4, 1 | 01a257df-955a-7184-c73d-deb8e79cffd0 | ip-172-31-2-59 |
| ext4, 2 | 01a257df-96ae-7188-f477-64e214b0f35c | ip-172-31-10-110 |
| xfs, 1 | 01a257df-97f5-71d1-1c04-43f808138a19 | ip-172-31-0-206 |
| xfs, 2 | 01a257df-9949-71da-2499-da323f6841b7 | ip-172-31-6-63 |
| ext4, 3 | 01a2580f-4e18-71ad-7015-1f109c43a6fe | ip-172-31-11-103 |
| xfs, 3 | 01a2580f-4f05-717b-d93b-e19d97cb9e15 | ip-172-31-5-125 |

Set 3 is a third run of I2, made for the live-record count; it is not one
of the gate's two sets, and every I2 criterion passed in it too (below).

No recorder exited early in any run.

**R2: pass** on ext4 and xfs, at every point, in every set. `Archive::open`
+ `read::catalog`, 15 opens per arm at random instants in a 120 s window
before each point; median in ms (v5 reference / v6, with T):

| fs, set | 1 h | 2 h | 4 h | slowest of 15 at 4 h, v5 / v6 |
|---|---|---|---|---|
| ext4, 1 | 10.22 / 6.55 (0.37) | 12.73 / 6.68 (0.38) | 19.41 / 7.18 (2.77) | 816 to 848 / 18.4 |
| ext4, 2 | 12.46 / 7.04 (0.76) | 13.13 / 6.44 (2.19) | 18.75 / 7.17 (1.56) | 665 to 701 / 9.9 |
| xfs, 1 | 9.65 / 6.61 (0.73) | 13.99 / 6.56 (1.46) | 23.38 / 7.68 (0.70) | 522 to 575 / 12.7 |
| xfs, 2 | 11.16 / 6.68 (0.51) | 13.28 / 6.88 (2.02) | 23.30 / 7.72 (0.70) | 761 to 785 / 12.9 |
| ext4, 3 | 9.77 / 5.93 (0.94) | 13.95 / 7.28 (1.10) | 18.91 / 7.05 (0.57) | 757 to 762 / 8.5 |
| xfs, 3 | 10.91 / 6.20 (0.37) | 13.78 / 6.76 (0.41) | 24.34 / 7.31 (1.02) | 193 to 226 / 10.0 |

No v6 open read more after the index than the cadence allows: at most
5,734,864 bytes and 156 records, against max(16 MiB, 4 × the index) and
4,096. The index record was 0.82 MB at 1 h, 0.92 MB at 2 h and 1.12 MB at
4 h. No open restarted its backward search. As predicted, v6's open grew
with the index (5.9 to 7.7 ms) and v5's with the recording (9.4 to 24.3 ms).

**W3: pass** on ext4 and xfs. Close time from SIGTERM, in s, the arms
stopped 2 minutes apart in the order rotated by set:

| fs, set | v5a | v5b | v5c | v6a | v6a's rebase at close |
|---|---|---|---|---|---|
| ext4, 1 | 2.310 | 2.731 | 2.228 | 2.773 | ran: 169,439,136 bytes in 870 ms, 194.8 MB/s |
| ext4, 2 | 2.555 | 2.545 | 2.772 | 2.653 | ran: 170,547,384 bytes in 981 ms, 173.9 MB/s |
| xfs, 1 | 2.299 | 2.702 | 2.084 | 2.607 | ran: 168,112,408 bytes in 760 ms, 221.2 MB/s |
| xfs, 2 | 2.632 | 2.609 | 2.787 | 2.427 | ran: 170,627,456 bytes in 886 ms, 192.6 MB/s |
| ext4, 3 | 2.128 | 2.349 | 2.104 | 2.777 | ran: 167,043,400 bytes in 970 ms, 172.2 MB/s |
| xfs, 3 | 2.012 | 2.348 | 2.151 | 2.726 | ran: 170,852,448 bytes in 854 ms, 200.1 MB/s |

v6a was at most 0.43 s slower than the slowest v5 arm (set 3), inside the
5 s allowance and well under the 10 s bound. The rebase dominates v6a's
close, as predicted, at 172 to 221 MB/s. Reported, not gated: at those
rates the rebase copies 861 to 1,106 MB of live bytes inside its 5 s
deadline. The 4-hour recording had 163 to 167 MB live at close, so a
24-hour one, by linear extrapolation, would have about 1,000 MB. That is
above `REBASE_AT_CLOSE_MAX_LIVE` (256 MiB, `src/archive/store/space.rs`),
so this build does not start the rebase at close of such a recording, and
its close time does not depend on the copy rate: the finished file keeps
its holes. At I2's rate of about 41 MB of live bytes an hour (163 to
167 MB after 4 hours), a recording passes 256 MiB (268 MB) after about
6.5 hours. The rebase while writing stops at the same limit (FORMAT-v6
§10.6), and on I2 its trigger never held (S2: apparent size about 12
times live bytes at 4 h, against 16 times), so at I2's rate a recording
is not rebased while writing before it passes the limit (by linear
extrapolation). By linear
extrapolation, not measured, a 24-hour recording would finish at about
12 GB apparent for about 1 GB live. Corrected 2026-12-09: this paragraph
first said a 24-hour recording was at the edge of the 5 s deadline. The
open question is under "Verdicts".

**S1 on I2: pass** on ext4 and xfs (`v6a` allocated within the floor of
v5):

| fs, set | v5a / v5b / v5c allocated | v6a allocated | v6a apparent |
|---|---|---|---|
| ext4, 1 | 171,716,608 / 172,453,888 / 173,813,760 | 166,383,616 | 169,439,136 |
| ext4, 2 | 176,283,648 / 173,240,320 / 174,411,776 | 167,497,728 | 170,547,384 |
| xfs, 1 | 170,897,408 / 171,634,688 / 173,289,472 | 165,052,416 | 168,112,408 |
| xfs, 2 | 176,709,632 / 174,112,768 / 174,624,768 | 167,563,264 | 170,627,456 |
| ext4, 3 | 173,506,560 / 174,288,896 / 171,470,848 | 164,020,224 | 167,043,400 |
| xfs, 3 | 177,795,072 / 178,356,224 / 175,570,944 | 167,809,024 | 170,852,448 |

The arms stop 2 minutes apart, so the last one holds up to 6 minutes more
recording than the first; in set 1 `v6a` was stopped last and still was
the smallest. `v6a`'s apparent size is about 3.06 MB above its allocated
size. These runs are at e2be0d5, whose rebase copy wrote an `Index` part
way, the S1 defect fixed above. Inferred from sizes, not measured record
by record: the copy commits in batches of up to 64 MiB, so a copy of
about 167 MB passed the cadence after two or three commits and wrote two
or three part-way `Index` records of about 1.1 MB, which their whole
blocks being punched would account for; the close line reports
3,031,040 punched bytes. The rebase at close was not run again after the
fix.

**S2: pass** on ext4 and xfs, all five conditions, at every sample from
30 minutes to 4 hours (22 or 23 samples per run), in all three sets:

- `v6a` allocated within the floor plus B of v5 at every sample; the
  smallest margin was 39.9 MB (ext4 set 3).
- No refused punch. `punchable_bytes` at most 4,169,728, within 4 MiB plus
  `last_commit_punchable_increase`.
- The oldest live WAL record's rows were at most 300 s older than the
  newest tick, within 360 s.
- Growth over the last 2 hours, bytes per minute (v5 reference / v6a,
  allowance = floor + 5% of the reference): ext4 set 1 693,990 / 684,569
  (54,528); ext4 set 2 563,659 / 436,391 (159,026); xfs set 1 687,772 /
  639,172 (39,414); xfs set 2 573,538 / 559,727 (140,507); ext4 set 3
  675,860 / 561,166 (146,554); xfs set 3 695,074 / 491,156 (162,380).
- The L bound (allocated at most L + 17 MiB + the punchable limit + two
  blocks per live record) needs the live-record count, which sets 1 and 2
  did not print. On set 3 it held at every sample on both filesystems,
  with the smallest margin 12.6 MB (ext4) and 11.1 MB (xfs), at 30
  minutes.
- Reported: the dead bytes not yet punched peaked at 3.7% to 4.6% of
  allocated bytes, under the 5% at which the gate asks for a layout
  finding. The other terms of B at each sample are in `analyze_live.py`'s
  output for each run. Rebase while writing did not run: apparent size
  reached 1.92 to 1.97 GB at 4 h, below its trigger of
  max(1 GiB, 16 × live bytes), about 2.7 GB.

#### S3 (I3)

Mode `i3`: four `rezolus hindsight` processes (`v5a`, `v5b`, `v5c` with
`rezolus-v5`, `v6a` with `rezolus-v6`), each with its own `buffer_dir` on
the filesystem under test, against one rezolus agent at a 1 s interval for
4 hours, with `loadgen` as in I2 and `DENDRO_SPACE_STATS=1`. Library
78fd58e (binaries of 78fd58e, harness of 3daccd0). Sets 4 and 5 are the
gate's two sets (sets 1 to 3 took no samples; see the harness faults
above). `python3 -I gate2/analyze_live.py --i3 run.log`.

| fs, set | experiment | host |
|---|---|---|
| ext4, 4 | 01a25856-e834-7179-e553-4384c3357992 | ip-172-31-14-204 |
| ext4, 5 | 01a25856-e900-7193-7cb6-edf6dc421def | ip-172-31-9-44 |
| xfs, 4 | 01a25856-e9cb-71ed-1f0f-c0361800ac46 | ip-172-31-10-190 |
| xfs, 5 | 01a25856-ea91-71bb-cf97-4159516cc8de | ip-172-31-12-37 |

The rebase while writing ran in every run, three times, at about 60 to 64,
120 to 128 and 180 to 195 minutes, each time because apparent size passed
1 GiB (`"rebase_trigger":"apparent"`; 16 × live bytes was about 720 MB).
Each copied 20.3 to 35.6 MB of live bytes in 78 to 170 ms. hindsight's
15-minute buffer writes and retires about 1 GB an hour, so the measured
build punches and also rebases inside the S3 window, and the window has
no stretch of punching alone after the first hour.

**S3, the bound: pass** on ext4 and xfs, in both sets, at every sample
from 1 to 4 hours (20 or 21 samples per run). `v6a` allocated was
within the floor plus B of v5 at every one; the smallest margin was
14.3 MB (xfs set 5, at 205 min). No refused punch or preallocation.

| fs, set | `v6a` allocated, smallest to largest sample, 1 h to 4 h | v5 reference, smallest to largest | growth 2 h to 4 h, `v6a` / v5 reference |
|---|---|---|---|
| ext4, 4 | 33.6 to 82.7 MB | 33.6 to 55.7 MB | -18.5% / -17.7% pass |
| ext4, 5 | 29.2 to 85.2 MB | 32.8 to 56.6 MB | +8.7% / -15.0% FAIL |
| xfs, 4 | 33.6 to 65.6 MB | 30.9 to 39.3 MB | +47.4% / -11.5% FAIL |
| xfs, 5 | 26.3 to 87.8 MB | 32.1 to 56.8 MB | -55.4% / -29.0% pass |

**S3, growth: pass on ext4 and xfs under the reproduction rule**, which
fails a criterion only when both sets fail: each filesystem passed in one
set. The statistic does not measure a trend here. It compares two single
samples, and `v6a`'s allocated size moves with the rebase cycle and by up
to one 16 MiB preallocation chunk: 32 or 48 MiB at the sample written at
each rebase, 56 to 88 MB at the next sample 10 minutes later, then lower
until the next rebase. Which samples fall at 2 h and 4 h decides the
result. In xfs set 4 the sample nearest 2 h is the one written at the
rebase itself (120.2 min, 32 MiB), which gives +47%; in xfs set 5 the
4-hour sample is late in a cycle with less live data (L 23.4 MB,
allocated 26.3 MB), which
gives -55%. In ext4 set 5 both samples are late in their cycles (60 and
50 minutes after a rebase); allocated minus L was 1.6 MB at 2 h and
11.3 MB at 4 h, a difference inside one preallocation chunk, which gives
+8.7% against v5's -15.0%. The mean of `v6a`'s allocated samples in each
of the three rebase intervals, in MB, was at most 2.3 MB (4.5%) higher
in the third interval than in the first: ext4 set 4 51.1, 59.2, 53.4;
ext4 set 5 54.4, 53.4, 55.6; xfs set 4 52.0, 51.1, 51.0; xfs set 5 54.9,
58.0, 37.0. That per-interval mean is the statistic that shows whether
retention bounds the file through the rebase cycle; it is reported here,
and the criterion is reported as defined.

#### Verdicts

Per criterion, on ext4 and xfs (APFS not gated). "Rule" is the
reproduction rule: a criterion fails only if it fails in both sets.

| criterion | ext4 | xfs | sets |
|---|---|---|---|
| Correctness 1 and 2 | held (check 2 on 350 of 519 queries on 4 h) | held (same) | every I4 input and `s1` run |
| W1 tick median | pass (rule; failed set 1 and set 3) | pass (rule; failed set 2 and set 3) | I1 1, 2 (3 extra) |
| W1 tick p99 | pass | pass | I1 1, 2, 3 |
| W1 timer sum | FAIL (replaced, below) | FAIL (replaced, below) | I1 1, 2, 3 |
| W1 busy time per trial (owner, 2026-12-09) | pass | pass | I1 3 |
| W2 (seal median, p90, `seal_capped` + `sync`) | pass | pass | I1 1, 2, 3 |
| W3 | pass | pass | I2 1, 2, 3 |
| R1 | pass | pass | I4 4 h: ext4 2 (warm), xfs 1, 2 |
| R3 | pass | pass | I4 4 h: ext4 2 (warm), xfs 1, 2 |
| R4 | pass | pass | I4 4 h: ext4 2 (warm), xfs 1, 2 |
| Q1 | pass (1-hour sets, library 29e9902) | pass (1-hour sets, library 29e9902; 12 of 14 sections on 4 h at 78fd58e) | I4 1 h: 1, 2 each |
| Q2 | pass (1-hour sets, library 29e9902) | pass (1-hour sets, library 29e9902) | I4 1 h: 1, 2 each |
| S1, `v6c` (I4) | pass | pass | I4 4 h: ext4 2, xfs 1, 2 |
| R2 | pass | pass | I2 1, 2, 3 |
| S1, `v6a` (I2) | pass | pass | I2 1, 2, 3 |
| S2 | pass | pass | I2 1, 2, 3 |
| S3, bound | pass | pass | I3 4, 5 |
| S3, growth | pass (rule; failed set 5) | pass (rule; failed set 4) | I3 4, 5 |
| R5 (reported) | warm 0.42 s, 395 MB/s | warm 0.39 to 0.43 s, cold 16.9 to 17.4 s | I4 4 h |

Placebo comparisons failed on the first sets in 5 of 50: ext4 2 of 16
(I1 set 1 none, I2 set 1 one, I4 one, from set 2, the only ext4 set on
the 4-hour input, warm), xfs 3 of 34 (I1 set 1 one, I2 set 1 two, I4 set
1 none). The count covers I1, I2 and the 4-hour I4 first sets; the
1-hour I4 first sets' 32 Q1 and Q2 placebo comparisons, on which Q1 and
Q2 are judged, had no failure and are not in it. The limit of 4 applies
to the run's comparisons on all platforms together (the 87 it was chosen
for count each platform), so 5 is above it: by the rule the floor is too
narrow for these hosts, which put the Gate 2 verdict to the owner. Per
filesystem neither count is above 4. The owner accepted the
count of 5 on 2026-12-09, so the floor and the verdicts above stand.

**Failed criteria and their causes.**

- W1 timer sum fails by 2.3x to 2.9x in every set because of how the
  criterion is defined; the owner replaced it (below). v6's writer is
  outside tick, timer and seal iterations for 26 to 33 s of each 60 s
  trial (`busy_ms`; the `sync` iterations after seals take about 2 s of
  that), so 15.7 to 17.0 timer
  iterations per trial run on their own (v5: 7.1),
  and they hold about 90% of its timer work; the criterion sums only those
  iterations. v5, busy for 44 to 50 s, runs about 60% of its timer work in
  tick, seal and `other` iterations, which the criterion does not count.
  Per timer iteration the formats cost about the same (7.8 and 8.4 ms).
  The criterion as defined does not measure the cost of the timer work.
  The owner replaced it on 2026-12-09 with the writer's busy time per
  60 s trial as `busy_ms` measures it (tick, timer and seal iterations):
  the median over trials of v6's must be at most the v5 reference's, with
  no T. Measured in set 3 only (the set 1 and 2
  bench did not record it), 15 trials of `v6a` and 45 of `v5a` to `v5c`
  on each filesystem: per-trial busy time was 32 to 34 s for v6 and 45
  to 50 s for v5 on ext4, and 27 to 32 s and 44 to 47 s on xfs; every v6
  trial was below every v5 trial, so the verdict does not depend on the
  statistic. The replacement passes on both. `busy_ms` leaves out `other`
  iterations; v6's are the `sync` after each of about 78 seals per trial
  (W2's count). Each runs inside that seal's end-to-end `seal_capped` +
  `sync` time, whose median was 27 to 30 ms, so they come to about 2 to
  2.5 s per trial (inferred from the median, not measured), against a
  margin of 11 s or more.
- W1 tick median passes only under the rule, and failed in two of three
  sets on each filesystem, by 13% to 50%; listed as a defect in v6.
  Measured: an extending `O_DSYNC` write by `dd` costs 2.2x an overwrite in
  place on ext4 and about 1.8x on xfs. Inferred: v6's commit, a `pwrite`
  that always extends the file and an `fdatasync`, pays that cost.
  Committing at the overwrite cost needs a file longer than its log, a
  change to FORMAT-v6 §8.1, with the `i1sync` measurements above. The
  owner decided on 2026-12-09 to make that change. Done on 2026-12-09: with
  the file longer than its log, the median passes in all four sets
  measured ("Commits at the overwrite cost").
- S3 growth passes only under the rule. Its failures come from where the
  2-hour and 4-hour samples fall in the rebase cycle and in the 16 MiB
  preallocation, not from growth (see S3).

**Found by review, listed for the owner, fixed after Gate 2.** A handle that runs
`ArchiveMut::rebase` and then closes with nothing appended writes a second
`Index` and `Closed`; the rebase's `Index` becomes dead and its whole
blocks are punched, so the finished file has a hole of about one `Index`
(reproduced by the reviewer on APFS: 1.36 MB for a 1.36 MB `Index`). The
rebase at close does not do this: its copy has no `Index` until the close
writes one. Avoiding it means a close that writes only `Closed` after an
`Index` that already covers the log, a change to FORMAT-v6 §4.4. No Gate 2
criterion measures this path. The owner decided on 2026-12-09 to make that
change, and it was made after Gate 2: a close whose log ends with an
`Index` writes only `Closed` (FORMAT-v6 §4.4). The test
`a_close_after_a_rebase_that_added_nothing_writes_only_closed_and_leaves_no_hole`
measured a 219,336-byte hole on APFS (apparent 21,661,896 bytes, allocated
21,442,560) with the close's `Index` restored, and none with the fix.

**Reported for the owner, not a gate.** A 24-hour recording (about
1,000 MB live by linear extrapolation from I2) is over
`REBASE_AT_CLOSE_MAX_LIVE` (256 MiB), so its close does not rebase it and
the finished file keeps its holes (see W3). Open: whether a finished
recording with more than 256 MiB live, which is not rebased at close and
keeps its holes, is acceptable.

### Commits at the overwrite cost (2026-12-09)

The W1 tick median defect above, addressed. FORMAT-v6 §10.1 now has a live
writer keep the file longer than its log: when an append ends past the
file's length, the writer `pwrite`s zeros to the next multiple of 8 MiB
past it, so later commits overwrite blocks already written and inside the
size. Close truncates to the log. The format changes are in §8.1, §10.1 and
the sections they touch.

**Prediction, written into the SystemsLab context description before the
runs.** v6a's tick median falls to about the overwrite cost plus 1.5 ms, 4.5
to 6.5 ms on both filesystems, while v6noext stays at 9 to 11 ms; v6a passes
W1's median against v5 in every set; v6a's p99 stays within T of v6noext's.
In `i1sync`, overwriting unwritten extents costs about as much as extending
(at least 1.7x an overwrite), and overwriting synced zeros costs the same
as an overwrite. Refuted if v6a's median is within 10% of v6noext's on the
same host, or if overwriting unwritten extents costs about as little as an
overwrite (then writing zeros is not needed).

**Method.** SystemsLab context 01a25bf6-adad-70c6-f82b-32ae830c3700, tag
`ec2-c7i-xlarge`, kernel 6.12.111, ext4 and xfs on a 24 GiB loop device as
in Gate 2. Binaries of 2d7eaba, a commit of the branch before it was
rebased onto 0.9.0-alpha.2; its source is the context's
`dendro-src-2d7eaba88c0c.tgz` (build experiment
01a25bf6-af3d-7106-4a8d-fc90b7d92148). The `v6a` arm runs the change;
`v6noext` is the same binary with the extension switched off at run time
(`gate2::NO_EXTEND`, the earlier behaviour: `FALLOC_FL_KEEP_SIZE`
preallocation, every commit extends the file). Mode `i1ext` is `i1` with the
`v6noext` arm added: 15 trials of 3,000 ticks, arms rotated. Mode `i1sync`
adds two `dd` cases to the earlier three: an `O_DSYNC` write over extents
`fallocate` allocated inside the file's size (unwritten), and over zeros
written and synced beforehand. The measured build predates the per-handle
length offset (the commit "Each writing handle offsets its extension
lengths"), which only adds less than 4 KiB to each extension length. The
rebase onto 0.9.0-alpha.2 brought in the close that writes only `Closed`
after an `Index` (§4.4). It changes the close and what `write_index`
records, not the append or commit path a tick takes, so the tick figures
below were not measured again.

`i1ext`, medians over 15 trials, ms (`analyze.py`; T as in Gate 2):

| fs, set | experiment | host | tick median v5 ref / v6a / v6noext (T) | tick p99 v5 / v6a / v6noext | timer sum v5 / v6a / v6noext (T) | seal median v5 / v6a / v6noext |
|---|---|---|---|---|---|---|
| ext4, 1 | 01a25bfd-dac1-71c9-8b98-059d8cb22458 | ip-172-31-0-129 | 11.02 / 5.65 / 11.10 (0.33) | 24.96 / 11.69 / 12.76 | 35.8 / 79.5 / 148.2 (2.1) | 236.0 / 8.1 / 14.2 |
| ext4, 2 | 01a25bfd-db9a-7145-2310-c83feae51b88 | ip-172-31-2-167 | 10.52 / 5.45 / 10.54 (0.32) | 23.26 / 11.09 / 12.34 | 36.0 / 76.1 / 143.6 (1.6) | 244.5 / 8.1 / 13.8 |
| xfs, 1 | 01a25bfd-dd5e-7105-e874-9fba22790be1 | ip-172-31-11-60 | 9.45 / 5.84 / 9.48 (0.28) | 21.88 / 10.23 / 11.35 | 51.5 / 79.9 / 133.8 (1.7) | 256.2 / 8.0 / 12.5 |
| xfs, 2 | 01a25bfd-de1d-71da-4dcb-3037ef352578 | ip-172-31-3-40 | 5.65 / 4.04 / 8.83 (0.17) | 19.48 / 8.92 / 10.67 | 61.7 / 51.5 / 124.8 (1.9) | 336.2 / 6.7 / 11.8 |

v6a against v5: tick median 28% to 49% below the reference, pass in all
four sets; p99 and seal statistics pass in all four, as before. The timer
sum fails in three sets and passes in xfs set 2; it is about half of
v6noext's in every set. Placebo failures: 1 of 5 in ext4 set 2 (the timer
sum), none elsewhere. v6noext reproduces the Gate 2 result: its tick median
is within 0.7% of v5's on the three hosts where v5 ran at 9.5 to 11 ms, and
fails by 56% on xfs set 2, where v5 ran at 5.7 ms. Both v6 arms ended every
trial with the same apparent size (296,264,216 bytes) and allocated size
(178,606,080 bytes), measured after the trial's writer closed, so the
close left no zeros past the log.

`i1sync`, three repeats, µs per `O_DSYNC` write of 51,200 bytes:

| case | ext4 (01a25bfd-dc67-71dd-a1ec-04d550b8c08b) | xfs (01a25bfd-df2e-7143-aab7-4b63b48f5873) |
|---|---|---|
| append, extending the file | 8,925 / 8,473 / 8,395 | 5,888 / 6,748 / 6,749 |
| overwrite in place | 4,003 / 4,023 / 3,895 | 4,127 / 1,797 / 3,909 |
| append into a `FALLOC_FL_KEEP_SIZE` preallocation | 8,973 / 9,051 / 9,042 | 7,880 / 7,609 / 8,172 |
| overwrite unwritten extents inside the size | 8,911 / 8,889 / 8,947 | 7,926 / 7,825 / 8,238 |
| overwrite zeros written and synced | 1,219 / 1,219 / 1,255 | 2,057 / 1,956 / 2,245 |

Tick medians from the 4 trials beside them, ms: ext4 v5a 9.7 to 10.2, v6a
4.9 to 5.2, v6noext 9.9 to 10.1; xfs v5a 6.4 to 6.7, v6a 4.4 to 4.6,
v6noext 9.3 to 9.7.

**Against the prediction.**

- Holds: v6a's tick median is 38% to 54% below v6noext's on the same host
  in every `i1ext` set, so the refutation (within 10%) did not happen. It
  is 5.45 to 5.84 ms in three sets, inside the predicted range, and 4.04 ms
  in xfs set 2, below it. v6a passes W1's median against v5 in every set,
  including xfs set 2, where v5 was on its fast level.
- Holds: v6a's p99 is below v6noext's in every set.
- Holds: overwriting unwritten extents cost 2.2x an overwrite on ext4 and
  2.0x on xfs (medians of three), the same as extending. Allocating the
  space ahead with `fallocate`, with or without `FALLOC_FL_KEEP_SIZE`, is
  ruled out, and the zeros must be written.
- Wrong: overwriting synced zeros did not cost the same as an overwrite.
  It cost 1.2 ms on ext4 against 4.0 ms, and 2.0 to 2.2 ms on xfs against
  1.8 to 4.1 ms. I don't know why writing over zeros is cheaper on ext4
  than writing over data; the overwrite case writes over the bytes the
  append case left. It does not change the design: a commit writes over
  zeros, which is the cheaper case.

**Verdict on W1.** With the change, the tick median and p99 pass on ext4
and xfs in both sets. The timer sum still fails in three of four sets; v6a
halves it against v6noext because its timer-iteration commits are cheaper
too, and the criterion's problem described under "The timer sum" (it
counts about 90% of v6's timer work and 40% of v5's) is unchanged. APFS is
not gated (a local smoke run showed v6a and v6noext within noise: 0.81 to
0.88 ms against 0.88 to 1.03 ms tick median, not measured on SystemsLab).

**What it costs.** While a writer runs, a byte of the log is written up
to twice: bytes inside the file's length are written first as zeros and
then as the record, and the part of a record that crosses the length is
written once. Once per 8 MiB of log one commit
also writes and syncs 8 MiB of zeros and a size change; that commit is in
the p99 above, which still passes. The apparent and allocated size of a
running file exceed the log by the zeros FORMAT-v6 §10.5 bounds: less than
8 MiB plus 4 KiB past the furthest byte of a record written, a failed
append's included, plus one block for each index, failed append and
writer open since the last append that ended past the largest length the
writing handle had seen and whose sync succeeded (`extend_past` in `src/archive/v6/writer.rs`: the target
is the next multiple of 8 MiB past the append plus the handle's offset, at
most 4,088 bytes, or one block past the largest length the handle has had,
which starts at its open's length, after a kill the length the killed
writer left). An append that ends past that largest length and whose
sync succeeds resets the count; crossing an 8 MiB multiple of the log
does not. A failed append
raises the largest length before its sync fails, so its record's end is
where the bound counts from: one failed 12 MiB commit and then a small one
left a 632-byte log in a file of 16,783,632 bytes
(`the_length_bound_counts_a_failed_appends_record`). The review of 4645e33 measured the case with no append between
indexes: from a 1 MiB log, 12,944 `write_index` calls, until the log passed
8 MiB, left the file 53,002,704 bytes past its log; the earlier text gave
8,511,488. After close they exceed it by nothing.

**APFS.** Not gated (owner, 2026-12-08). A smoke run on a laptop, 300
ticks per arm and two trials each, gave tick medians of 0.81 to 0.88 ms
with the change and 0.88 to 1.03 ms without, which shows no effect at that
resolution. Windows is not measured.

**Review of the branch (2026-12-09).** Four changes came out of it.

- A full volume. When the zeros that move the length after an index could
  not be written, the writer held every later punch, so retention freed
  nothing. Reproduced on APFS with a 64 MiB disk image filled by another
  file, an archive taking four rounds of eight 128 KiB segments, each
  evicted and followed by `reclaim`: `punched_bytes` stayed 0 and
  `punchable_bytes` reached 4,202,496. On that volume a growing and a
  shrinking `ftruncate` both failed with `ENOSPC`, and `F_PUNCHHOLE`
  succeeded. The writer now grows the file to the same target with
  `ftruncate`, and where that fails, punches the whole blocks of zeros
  after its log first and grows again. With that, each round freed about
  1 MB (1,044,480 then 1,052,672 bytes). Growing without the punch of the
  zeros still freed nothing on APFS. ext4 and xfs on a full volume were
  not measured; the test models both: a growth that succeeds, and one that
  fails until a punch.
- Rebased handles where preallocation is refused stopped writing zeros:
  `extends_ahead` required `can_prealloc`. That condition is gone.
- Reader opens under write load. With zeros after the log, an open never
  finds the log reaching the length it read, so before this round every
  index and every crossing of the length during an attempt restarted it.
  Measured on the laptop (APFS) with `opens_under_a_backfill`: a writer
  appending 256 KiB commits at 207 to 210 MB/s for 10 s, a reader opening
  in a loop.

  | reader reads | build | opens | restarted | failed (`Evicted`) | open p50 |
  |---|---|---|---|---|---|
  | as is | zeros, before the fix | 1,895 (5 s) | 70 | 0 | 1.5 ms |
  | 30 us added to each | zeros, before the fix | 23, 25 | 10, 10 | 0, 5 | 49, 43 ms |
  | 30 us added to each | no zeros (`no_extend`) | 42, 46 | 0, 3 | 0, 0 | 89, 66 ms |
  | 30 us added to each | zeros, with the fix | 40, 42 | 1, 3 | 0, 0 | 85, 76 ms |
  | as is | zeros, with the fix | 2,295 | 15 | 0 | 2.4 ms |

  The 30 us stands for a slower disk or a larger catalog; it is not a
  measured device. Step 6 of §4.2 now also takes the log when the record
  at its end checks whole, blobs included, and is numbered next, which a
  punch cannot produce. One run per row except where two values are
  given; the open counts are small, so the failure rates carry a wide
  uncertainty.
- Wording: the synced rule in two doc comments, the size docs, the size
  bound, and the measurement history moved here from FORMAT-v6 §10.1.

None of these changes the append or commit path a W1 tick takes on ext4
or xfs: the full-volume code runs only when a zero write fails;
`extends_ahead` has the same value where `fallocate` works, as it does on
both; and the step 6 change is in a reader's open. So the tick figures
above were not measured again.

**Review of 4645e33 (2026-12-09).** Two failures on a full volume, a wrong
size bound, and an untested check.

- A full volume, filled again. The fallback above punched every whole
  block of zeros after the log, so once the volume filled again the next
  records had no allocated bytes to land in. Reproduced on a 64 MiB APFS
  disk image: create an archive, fill the volume from another file, then
  in each round write eight 128 KiB segments, evict them and `reclaim`,
  and fill the volume again before the next round. Two runs each, the
  same both times:

  | build | round 0 freed | refill | round 1 | round 2 |
  |---|---|---|---|---|
  | 4645e33 | 1,044,480 | 8,376,320 | first append `ENOSPC` | |
  | main (2fee54f) | 1,044,480 | 1,183,744 | freed 1,052,672 | first append `ENOSPC` |
  | with the fix | 1,044,480 | 1,105,920 | freed 1,052,672 | first append `ENOSPC` |

  Round 2's failure is the same on main: a probe write over allocated
  bytes at the log's end succeeded, and its `F_BARRIERFSYNC` and `fsync`
  both returned `ENOSPC`. The fix punches the allocated zeros from their
  end, a block and then twice what it punched before, until the grow
  succeeds, and leaves the rest allocated. On a separate image (one run),
  a grow of a file holding 8 MiB of written zeros failed after 4, 8, 16
  and 32 KiB of them were punched, and succeeded at 64 KiB; that
  threshold is why the punch doubles instead of stopping at one block.
  The test's model of a full volume was wrong too: it ended on any punch,
  including of a range that was already a hole, and let writes over holes
  succeed. It now ends only on a punch of a range that held data, and
  fails writes over a hole or past the end of file and truncates while it
  lasts. ext4 and xfs on a full volume were not measured.
- A writer's open after a kill. Every killed writer leaves the file longer
  than its log, so every open after a kill truncates, and on a full APFS
  volume the shrinking `ftruncate` failed with `ENOSPC`: on the same disk
  image, a writer killed after eight segments, the volume filled, and
  `ArchiveMut::open` failed with "failed to truncate". Main opens the same
  case (its file ends at the log). The open now punches the whole blocks
  after the log when the truncate fails, and truncates again; on the image
  it then opened, and an eviction and `reclaim` freed 520,192 bytes (two
  runs).
- The size bound. The text said the zeros reset when the log crossed an
  8 MiB multiple. In `extend_past` they reset only when an append ends past
  the largest length the handle has seen, and an index, a failed append or
  a writer open before that can each add a block. The review measured
  12,944 `write_index` calls with no commits, from a 1 MiB log until it
  passed 8 MiB: the file ended 53,002,704 bytes past its log, against
  8,511,488 under the old text. The bound written then still counted from
  the end of the log, which a failed append's zeros pass; the review of
  a158a74 below corrects it.
- `written_after`'s check that the record at the log's end is numbered
  next had no test. A control in
  `an_open_takes_a_log_whose_next_record_was_written_during_it` now copies
  a whole commit numbered one past the next over that record during the
  open and expects a restart.

These changes run only when a zero write, a grow or a truncate fails, or
in tests: the fault model's checks compile to nothing without
`test-support`, which the gate2 bench does not enable. So the W1 tick was
not measured again.

**Review of a158a74 (2026-12-09).** A wrong size bound again, a gap in
the fault model, and one more way the open fails on a full volume.

- The size bound after a failed append. `extend_past` runs after the
  record's write and before its sync, so a failed append has already
  written its zeros and raised the handle's largest length; the truncate
  after the failure cuts the file to the log, and the next extension goes
  one block past that largest length. One failed 12 MiB commit and then a
  small one left a 632-byte log in a file of 16,783,632 bytes
  (`the_length_bound_counts_a_failed_appends_record`; the reviewer's
  scratch test saw 16,781,976 with another offset), against a length of
  8,397,432 the text allowed (the 632-byte log plus 8,396,800). Lowering the largest length to the length after the
  truncate would keep the bound, but a reader may have read the failed
  append's length, and a later extension could then reach it again, which
  breaks the rule that a length, once left, does not come back (§10.1)
  and with it the readers' unchanged-length check (§4.2 step 6, §12.1). So
  the bound is documented as it is: FORMAT-v6 §10.5 counts it from the end
  of the furthest record written, a failed append's included, and every
  other place that stated it now refers there. (Correction, review of
  1913b60: that wording still let the failed append reset its own count,
  and `archive_bytes` still restated the bound. See below.)
- The fault model let a write at or past the end of file succeed on a full
  volume: `SEEK_HOLE` there returns `ENXIO`, which `hole_from` turned into
  no hole. It now compares the offset with the length first. The
  full-volume tests' earlier mutations are still red at the same
  assertions.
- The open on a full volume. On the same 64 MiB APFS image, a shrinking
  `ftruncate` that stays inside one block failed with `ENOSPC` whenever one
  across blocks did (Python and Rust probes, 14 runs, every shrink
  failed). In the scratch crate that runs dendro, after one fill the
  open's shrink inside a block succeeded in every run, and so did a probe
  shrink across blocks (two runs); a second fill after a `sync()` took
  128 KiB more, and then every shrink failed. A killed writer's file cut to 8 bytes past its
  log, the volume filled: the open at a158a74 failed with "failed to
  truncate" (two runs), because no whole block followed the log to punch.
  The same with the killed writer's 8 MiB of zeros punched to holes before
  the fill, as a writer's full-volume fallback leaves them: the punch
  freed nothing and the open failed the same way. The open now keeps the
  length and overwrites the allocated bytes after the log that are not
  zeros, and both cases open (two runs each); the appends after them fail
  with `ENOSPC`, as §10.1 says they do once nothing allocated is left
  after the log. A first version overwrote every allocated byte, and in
  the holes case the open's sync then failed with `ENOSPC` (two runs), so
  bytes already zero are skipped. The model cannot show that last part:
  its syncs do not fail.
- Wording: "a second write of every byte of the log" is "up to twice"
  (the part of a record past the length is written once), and the open
  bench's writer ran at about 210 MB/s, not 200.

None of these touches a W1 tick on ext4 or xfs: the bound is text; the
model's checks are behind `faults.volume_full()`, which is `false` inline
without `test-support`; the open's fallback runs only after a truncate
fails. So the tick was not measured again.

**Review of 1913b60 (2026-12-09).** The bound's wording again, a zero
skip that was coarser than the text said, and two ways a length could
come back.

- §10.5 counted blocks "since an append last ended past the largest
  length", and the failed append that set that largest length is such an
  append, so the count after it read as zero. With the handle's offset
  fixed at 4,088 bytes and a failed record ending at 16,777,328, 112 bytes
  past 16 MiB, a small commit left a file of 25,174,008 bytes, above the
  25,170,032 that reading allowed (the reviewer's record ended at
  16,777,232, and the same length exceeded 25,169,936). The count
  now runs from the last append that ended past the largest length and
  whose sync succeeded, so the failed append adds its block;
  `the_length_bound_counts_a_failed_appends_record` fixes the offset and
  checks both the excess over the old reading and the new bound.
- `zero_allocated` compared and wrote per piece of up to 1 MiB, so a piece
  with one non-zero byte was written whole, the block before a hole
  included. It now compares and writes per file block. New test
  `zero_allocated_writes_only_the_blocks_that_are_not_zeros`: red with the
  comparison disabled and red with whole pieces written.
- The case this leaves, on the 64 MiB APFS image after two fills: a killed
  writer's file with its whole blocks after the log punched and the first
  120 bytes of a next record after the log, in the block before the hole.
  The open writes that block and its sync fails with `ENOSPC` (two runs);
  the same file with zeros there opens. main ef65025 fails the same open
  at its truncate (two runs). §10.1 says so. The model test's
  `(PartOfNext, None)` case opens, because the model's syncs do not fail;
  there, on macOS's own volume, the first block after the one written
  reads as data after the open's sync, the extension's fallback punches it
  and the length moves. Its comment now says that.
- A failed write could move the length without the handle recording it: a
  short write of a record that crossed the length, or a sync marker's.
  The truncate then cut back, and the next extension, one block past the
  recorded largest length, could reach the length the failed write had
  left. `truncate_tail` now reads the length into the largest length
  before it truncates; it runs only after a failure, at open and on a torn
  tail, never on a commit that succeeds. New fault `Fault::Short` (a short
  write that fails only its own call) and test
  `a_failed_short_writes_length_does_not_come_back`, red without the
  change. (Corrected in the review of c5aa9e2: this keeps an extension
  from returning to a length the handle left, but a record's own write
  could still end at one when the zeros failed, and `extend_past` then
  released a held punch at that length. See below.) §10.5 counts from the furthest byte of a record written, which
  covers a short write's bytes, and no longer names a record a killed
  writer wrote in full: the next open takes such a record into its log.
- Text: §2.4 says the open truncates or, on a full volume, overwrites with
  zeros; `archive_bytes` refers to §10.5 instead of restating the bound;
  the comment on the open's zero overwrite says which bytes readers do
  read (the backward search, the 4 bytes at the end) and why a non-zero
  `sync` there is safe; the a158a74 paragraph compares lengths with
  lengths.

The W1 tick is not affected: the new length read is in `truncate_tail`,
which no successful commit calls, and the zero overwrite runs only at an
open whose truncate failed.

**Review of c5aa9e2 (2026-12-10).** One confirmed finding and four
smaller items.

- A length could come back within a handle's life, and a punch then ran
  at it. `extend_past` cleared `punch_held` whenever a record crossed the
  current length, including when the record ended at or below the largest
  length the handle had had. With the zeros failing, the file stayed at
  the record's end. The reviewer's case, with the offset fixed and
  allocation failing: a short write took the file from 40,888 to 81,272
  bytes and the truncate cut it back; a commit and an index then ended at
  81,272 again, and `punched_bytes` went from 16,384 to 53,248 at that
  length. `extend_past` now clears `punch_held` only when the record ends
  past the largest length. An index then keeps its punch held, and on
  failed zeros the full-volume fallback grows the file past every length
  before the punch runs. New test
  `a_record_that_ends_at_a_length_left_earlier_does_not_release_a_punch`
  (same shape, measured reach): red without the change ("punched 126976
  -> 143360 at length 158360, a length left at 158360"). §10.1 and the
  §4.2 residual case now say that a record can end at a length left
  earlier when the zeros fail, and that the writer punches nothing until
  the length passes every length it has had. The §4.2 case also names
  what remains: after a punch, a failed append's truncate and a record
  ending at exactly a length a reader read, with failed zeros (or until
  its zeros land).
- `truncate_tail` skipped recording the length when the stat failed and
  truncated anyway. It now returns the stat error before the truncate, so
  `torn_tail` stays set and the next append retries. At open, an error
  there falls through to the punch-and-retry and then the zero overwrite,
  which uses the length the open read.
- `FaultPoint::Resize` was documented as not counted but was counted. It
  is now excluded in `counted()`. `grow_to` runs only after failed zeros,
  which no crash sweep injects, so no sweep's call count changes (the
  full suite passes unchanged).
- `Media::Memory` ignored `Allow::Short`. It now lands the first bytes and
  fails, as `sys::write_at` does, so a short write on an in-memory writer
  lands its bytes and fails as on a file; its sync and truncate are not
  fault points. New test
  `an_in_memory_short_write_fails_its_commit`: red when the short write
  is ignored (the commit succeeds).
- Text: §2.4 gives the open's order (truncate; punch the whole blocks
  after the log and truncate again; overwrite the non-zero blocks with
  zeros), which is the order in `LogWriter::open`. The failed-append
  example in §10.5, the CHANGELOG and `archive_bytes` is now the test's
  case: a 16,776,824-byte record and a small commit left 25,173,376 bytes
  of zeros after a 632-byte log.

The W1 tick is not affected. A crossing commit's `extend_past` gains one
comparison. The stat in `truncate_tail` and the fault-model changes run
on failure, at open or in tests only.

### Implementation scope for the gates

What the implementation must have before each gate runs, and what may wait:

- **Must, for both gates:** create, open and recovery (FORMAT-v6 §2–§4, §8,
  §9); the writer operations metriken-storage 0.14.2's `ArchiveWriter`
  calls on dendro's `Writer` and `SourceWriter` (`add_source`, `wal_tick`,
  `seal_capped`, `update_metadata`, `set_identity`, `evict_streams_before`,
  `discard_live_rows`, `finalize`, `sync`, `join`, and the heartbeat); every
  `ArchiveMut` operation reached from `rezolus record` and `rezolus
  hindsight` during I2 and I3, found by running those paths against the
  implementation with every unimplemented operation panicking by name
  (metriken-storage's converter and reindex paths, which call
  `insert_source`, `insert_segment_with_index` and `replace_segment_index`,
  are not run by either gate); the read methods and `sniff` result of
  FORMAT-v6 §12.2; `read_snapshot` without refresh (§12.1); the re-check
  against a refreshed view that returns `Evicted` (§12.3); preallocation,
  punching, the dead-record rules and the rebase at close (§10.1–10.3,
  §10.6); every copy-forward entry point of §14.3 (`Archive::open`'s
  conversion and its cache, the in-place conversion of `ArchiveMut::open` and
  `Writer::open`, `open_bytes`' in-memory conversion and
  `rewrite::copy_forward`); and the `ST_RDONLY`, sidecar (`-wal` and
  `-journal`, beside the symlink-resolved path) and `-lock` rules for
  reading v4 and v5 files (§14.2).
- **Must, for Gate 1:** the writer behaviour rows F5 to F14 test (dropped
  ticks counted, caller panics reported, a seal batch deduplicated, add and
  resume as one commit each, deferred seals counted, an unknown source
  refused whole, checked `seq` and `source_id` conversions);
  `snapshot_into` and `serialize`; `verify(Full)`, which the probe's check
  calls; the public calls the probe makes (its `src/main.rs`); and the
  0.8.3 helper that writes and holds v5 files for rows F2, L7 and C1.
- **Must, for Gate 2:** the `DENDRO_SPACE_STATS` output of S2, and
  `space_stats` with the fields of §10.7.
- **Must, as a functional test, not measured:** the carry-forward of §10.4,
  shown to trigger on a stream that never seals beside one that does, and to
  bound allocated bytes there.
- **May wait until after both gates:** documents, compaction, column
  projection, replication (including `ResetStream`), `copy_sources_into`,
  `copy_sources_into_as_copies`, Windows, network filesystems, the rolling
  rebase, and the tests of FORMAT-v6 §15 that neither gate includes
  (findings 11, 12 and 15 to 18). Those are part of building the format
  before it ships.

## Outcome

Open. The probe ran on 2026-11-18 and 2026-11-19; see the verdict above.
On 2026-12-02 the owner adopted the format for rezolus 6.0.0. It is
specified in [docs/FORMAT-v6.md](../FORMAT-v6.md), and its two acceptance
gates are written above (2026-12-02). The implementation is on `main`
(0.9.0-alpha.1). Gate 1 passed on 2026-12-08 (see "Gate 1 results"),
after two fixes to the library. Gate 2 ran on 2026-12-09 on ext4 and xfs
(APFS not gated; see "Gate 2 results"), after two more fixes to the
library (a hole in every copy, and a close that rewrote an unchanged
closed file). Every criterion passed except W1's timer sum, which failed
on both filesystems because the criterion counts only timer work run in
iterations of its own: v6's writer, idle for about half of each trial,
runs most of its timer work there, and v5 does not. W1's
tick median and S3's growth passed only under the reproduction rule.
On the 4-hour I4 input, Q1's total and Q2 were not measured: the query
processes of both formats ran out of memory on these hosts. On
2026-12-09 the owner accepted the placebo count (5 against a limit of 4)
and replaced the W1 timer-sum criterion with the writer's busy time per
trial, which v6 passes, so Gate 2 passed. Two changes follow it, both
decided by the owner on 2026-12-09: a close after a rebase with nothing
appended that writes only `Closed` (§4.4), now made, and a commit that
does not extend the file, to bring the tick median to the overwrite cost
(FORMAT-v6 §8.1). Open: whether a finished recording with more than 256 MiB live
(about 6.5 hours at I2's rate), which is not rebased at close and keeps
its holes, is acceptable.
