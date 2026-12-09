---
status: open
opened: 2026-12-09
updated: 2026-12-09
---

# The incremental rebase: archives over 256 MiB live, rebased in steps

## Goal

FORMAT-v6 §10.6 rebased in one pause, so the rebase while writing and the
rebase at close were limited to 256 MiB of live bytes. Gate 2
([2026-11-18-single-file-log-container.md](2026-11-18-single-file-log-container.md),
"Gate 2 results") measured I2 recordings growing about 41 MB of live bytes
an hour, so they pass 256 MiB after about 6.5 hours; at 4 hours their
apparent size was about 12 times their live bytes, and by linear
extrapolation (not measured) a 24-hour recording ends at about 12 GB
apparent for about 1 GB live. The owner decided on 2026-12-09 to build a
rebase that copies in bounded steps rather than first measuring or making
exports dense.

## Design

Implemented in `src/archive/store/dense.rs` (`Incremental`) and
`src/archive/store/space.rs` (`Build`, `build_step`, `build_finish`); the
format text is FORMAT-v6 §10.6, "The incremental rebase".

- The writer holds the rebase between messages: the new file's writer on
  `<path>.dendro-rebase` with its lock, and a map from each copied segment
  to the archive's references to its data and index.
- A step adds new sources, streams and document revisions, drops segments
  the archive dropped since they were copied, and copies up to
  `step_bytes` (64 MiB) of segments the copy lacks. Sealed segments and
  document revisions do not change once written.
- The final step runs once less than `step_bytes` is left. It restates
  what can change in place (segment indexes, identity, origin, heartbeat,
  completeness, floors, clock observations, bounds, live rows, caller
  rows), compares the copy's catalog with the archive's, and renames.
- A close with a rebase in progress runs its final step, whatever the live
  bytes, when at most 256 MiB of segments are left to copy; otherwise it
  abandons it. A close with none keeps the 256 MiB limit on live bytes.
- The trigger while writing is apparent > max(1 GiB, 2 × live), with no
  live-bytes limit (it was max(1 GiB, 16 × live) and at most 256 MiB live).

## Trigger options (for the owner)

At I2's rates (Gate 2: about 490 MB/h appended, 41 MB/h of it live), what
each candidate costs. Computed from Gate 2's rates, not measured:

| Trigger | File at close (24 h, ~1 GB live) | Rebase writes per hour |
|---|---|---|
| max(1 GiB, 16 × live), the old one, with no live limit | never fires for I2 (apparent stays ~12 × live): ~12 GB | 0 |
| max(1 GiB, 2 × live) (implemented) | at most ~2 GB | ~ the bytes that are not live, ~450 MB/h |
| apparent − live > 1 GiB | at most ~2 GB | ~live × 450 MB / 1 GiB: 0.4 GB/h at 1 GB live, growing with live |
| punched ≥ 25% of apparent (the close condition, while writing) | ~1.33 × live | ~3 × the bytes that are not live, ~1.35 GB/h |

With factor k, each rebase copies live bytes L and removes at least
(k − 1) × L, so rebases write at most 1/(k − 1) of the bytes that become
not live. At k = 2 that is at most the bytes appended. The absolute
threshold writes less while live is under 1 GiB and more above it. A
standing build that copies every segment as it is sealed and renames only
at close would write only the segments again (~41 MB/h) and close dense,
but would hold a second copy of the live bytes on disk for the whole
recording; it is not implemented.

Owner's choice, 2026-12-09: max(1 GiB, 2 × live), with no live-bytes
limit, as implemented.

Disk while a rebase runs: the temporary file holds up to the live bytes,
plus the segments retention evicts during the build (dropped from the copy
and punched after its index).

## Measurement plan (written before running)

`irbench` ([bench/](2026-12-09-incremental-rebase/bench/src/main.rs)): one
source, 32 streams, one 4,096-byte pseudo-random row per stream per tick
(131 KB a tick), each stream sealed every 300 ticks (staggered), segments
of every 11th byte of their rows. I2 appended about 135 KB of ticks a
second and grew about 41 MB/h live; this does the same per tick at 20
ticks a second, so live grows about 14 MB a minute and passes 256 MiB after
about 19 minutes. 45 minutes per run. Spec
[run.toml](2026-12-09-incremental-rebase/run.toml): SystemsLab
iop-aws instance, tag `ec2-c7i-xlarge`, a fresh ext4 or xfs on a 24 GiB
loop device with `--direct-io=on` backed by the root EBS volume, as Gate 2.
Two sets per filesystem. Library defaults: 64 MiB steps, 5 s budget,
trigger max(1 GiB, 2 × live).

Predictions:

1. Live bytes at the end: 600 to 700 MB.
2. The longest step pause (`rebase_ms` of `"rebase":"step"` lines): about
   0.3 to 0.4 s (64 MiB at Gate 2's 172 to 221 MB/s), under 1 s in every
   run, and not growing with live bytes. Refuted by any step over 5 s, or
   step pauses late in the run (over 256 MiB live) clearly longer than
   early ones.
3. The longest final-step pause: under 1.5 s (about 40 MB of live rows,
   under 64 MiB of segments, index, sync, rename). Refuted by any over 5 s.
4. Close time: under 1.5 s. With live over 256 MiB and, most likely, no
   rebase in progress at the end, the close does not rebase.
5. At close, apparent at most max(1 GiB, 2 × live) plus what one message
   appends; allocated about live plus one 16 MiB preallocation chunk;
   apparent / live at most about 2 (Gate 2's I2 at 4 h: about 12).
6. No tick dropped, no rebase skipped.

## Results (2026-12-09)

SystemsLab iop-aws instance, context 01a25bf9-29bd-70b2-28a1-9637cb4be03b,
tag `ec2-c7i-xlarge` (4 vCPU, kernel 6.12.111+deb13-cloud-amd64, 4,096-byte
blocks), dendro 1259ad0 (the implementation before the review fixes in the
next commit; of those, only the close's limit on the bytes left to copy is
on this path, and no run had a rebase in progress at close), rustc 1.100.1.
45 minutes at 20 ticks a second, 54,000 ticks per run.

| fs, set | experiment |
|---|---|
| ext4, 1 | 01a25bf9-2b71-718d-e775-8c32c652b61d |
| ext4, 2 | 01a25bf9-2c2f-71a8-3c6f-44c032453760 |
| xfs, 1 | 01a25bf9-2ced-7106-0894-f370bd0c5667 |
| xfs, 2 | 01a25bf9-2d9d-71bb-de97-17814d58f95e |

The workload is deterministic, so every run ended with the same content:
682,024,896 live bytes before the close. Every run rebased 10 times while
writing, at 119 to 635 MiB of live bytes, in 51 steps in all. No rebase was
skipped and no tick was dropped.

Pauses, from the writer's `DENDRO_SPACE_STATS` lines (`rebase_ms` per call):

| fs, set | longest step | median step, first 3 rebases (live < 270 MiB) | median step, last 3 (live 530 to 635 MiB) | longest final step | close | longest `wal` call | most behind schedule |
|---|---|---|---|---|---|---|---|
| ext4, 1 | 787 ms | 182 to 448 ms | 460 to 547 ms | 641 ms | 50 ms | 814 ms | 5.0 s |
| ext4, 2 | 510 ms | 139 to 159 ms | 499 to 504 ms | 645 ms | 55 ms | 698 ms | 3.6 s |
| xfs, 1 | 1,021 ms | 155 to 348 ms | 406 to 584 ms | 644 ms | 44 ms | 1,029 ms | 5.5 s |
| xfs, 2 | 517 ms | 171 to 222 ms | 502 to 508 ms | 647 ms | 46 ms | 655 ms | 3.5 s |

Every step copied 64 to 67 MB. Sizes at close (from `stat`):

| fs, set | live | apparent | allocated | apparent / live |
|---|---|---|---|---|
| ext4, 1 | 682,024,896 | 859,212,592 | 682,586,112 | 1.26 |
| ext4, 2 | 682,024,896 | 859,212,592 | 682,586,112 | 1.26 |
| xfs, 1 | 682,024,896 | 859,212,440 | 682,573,824 | 1.26 |
| xfs, 2 | 682,024,896 | 859,212,568 | 682,590,208 | 1.26 |

Against the predictions:

1. Live at the end, 682 MB: held.
2. Step pauses: refuted as stated. The prediction was 0.3 to 0.4 s, under
   1 s, and flat. Medians were 139 to 448 ms in the first three rebases and
   499 to 547 ms in the last three. Most later steps sit at 505 to 517 ms,
   which is 64 MiB at about 130 MB/s, near a gp3 volume's 125 MB/s baseline.
   The faster early steps fit an EBS burst being spent, but that is
   inferred and not measured: this design cannot separate live bytes from
   elapsed time, because both grew together. Each step copies a fixed
   64 MiB and syncs it, so its time is set by the device's write rate, not
   by the archive's size (by reading the code). Two steps went over 1 s:
   1,021 ms and 935 ms, both in xfs set 1's last rebase. Every pause was
   far under 5 s.
3. Final steps: held. 95 to 647 ms, under 1.5 s.
4. Close: held. 44 to 55 ms. The close did not rebase. It was "not due"
   (punched bytes under 25% of apparent five minutes after the last rebase
   while writing), not skipped for size. No run had a rebase in progress at
   close, so the close's final step was not measured here; the tests cover
   it.
5. Sizes at close: held. Apparent was 1.26 times live, under the 2 times
   the trigger allows, against about 12 times for Gate 2's I2 at 4 hours
   without this change. Allocated was live plus 0.5 MB.
6. No tick dropped and no rebase skipped: held.

Not predicted: the bench fell 3.5 to 5.5 s behind its 20 Hz schedule. A
rebase of 9 steps ran with 4 to 6 s from its start to its rename, because
a step runs before every message and 20 Hz sends one every 50 ms; the
writer copied for nearly all of each build. Nothing was dropped (the
bound-1 channel held the sender), and the bench caught up afterwards. At
I2's real 1 Hz a step would come once a second, so the same build would
span about 10 s with one 0.5 s pause each second; that is computed, not
measured. Pacing the steps is an open question for the owner.

The results tarballs (`run.log`, `rec.dendro.space-stats`) are the
experiments' artifacts.

## Round 2: a cap on the writer's time spent on steps

The owner's decisions of 2026-12-09: keep the trigger (above), and cap the
share of the writer's wall time that goes to steps at about a quarter,
because in the runs above the steps ran back to back and the bench fell up
to 5.5 s behind. Caller rows, restated whole at every final step, are a
separate follow-up.

### Design

After a step or final step whose pause took t, the writer runs no step for
3 × t (`RebaseWhileWriting::rest_factor`, default 3). Over any run of steps
and rests, steps then take at most a quarter of the time. A token bucket
was the alternative. It allows the same average share, but after a quiet
spell it lets several steps run back to back, and back-to-back steps are
what put the bench behind. The rest rule also needs no parameter beyond
the factor, and its state is one instant.

The final step rests and is rested for like any step. The cap gives way
in one case, so it never stops a build from finishing: a step that does
not lower the backlog below the smallest it has been in this build takes
no rest, and the next step follows at once. With copy rate C and append
rate W, rested steps alone shrink the backlog only when C > 4W; with this
rule a build finishes whenever C > W, as before the cap. At I2's rates W
is far below C/4, so the rule should not fire.

The writer's wait for a message ends when a rest does, so a writer with no
messages takes its next step without waiting for its 5 s heartbeat.

Tests in `tests/incremental_rebase.rs` and `tests/rebase_while_writing.rs`:
the share of time in steps is at most 0.3 with the default factor (0.50
under a factor of 1), a step that does not lower the backlog does not
rest, and an idle writer finishes a multi-step build in under 4 s (over
4 s with the wake removed).

### Prediction (written before running)

Same spec and bench as round 1 (`irbench`, 20 ticks a second, 45 minutes),
one set each on ext4 and xfs.

1. Step and final-step pauses are unchanged: steps of 0.5 to 1.0 s,
   final steps under 0.7 s. The cap changes when steps run, not what each
   copies.
2. A build takes about 4 times the sum of its steps' and final step's
   pauses: about 20 s for a 9-step build, against 4 to 6 s in round 1.
3. The bench falls at most about one step's pause behind, plus the time
   the writer needs to work through the ticks queued meanwhile: under
   1.5 s, against 3.5 to 5.5 s in round 1. Refuted if over 2 s. The
   longest `wal` call is about the longest step, under 1.1 s.
4. Rebases: 10 per run, none skipped, no tick dropped. Close under 1.5 s.
5. Apparent at close between 1.2 and 1.4 times live (1.26 in round 1).
   Longer builds append more during each rebase, and where the last
   rebase falls relative to the end decides the ratio. Refuted if over 2.

### Results (2026-12-09)

SystemsLab iop-aws instance, context 01a25ccc-9973-7004-dc98-8774a89f188e,
tag `ec2-c7i-xlarge` (4 vCPU, kernel 6.12.111+deb13-cloud-amd64, 4,096-byte
blocks), dendro d216680 (the cap; the review fixes after it change only
docs and a batch that these runs do not form), rustc 1.100.1. 45 minutes at
20 ticks a second, 54,000 ticks per run. One set per filesystem.

| fs | experiment |
|---|---|
| ext4 | 01a25ccc-a948-7154-180e-f11e7709f2a0 |
| xfs | 01a25ccc-aa06-71b5-c1ae-3894dcb04ec5 |

No tick dropped and no rebase skipped while writing in either run.

| fs | rebases finished | steps | median step | longest step | longest final step | build, start to rename | longest `wal` call | most behind schedule | close |
|---|---|---|---|---|---|---|---|---|---|
| ext4 | 10 | 51 | 155 ms | 483 ms | 231 ms | 0.8 to 6.1 s | 403 ms | 353 ms | 17 ms |
| xfs | 9, and one in progress at close | 47 | 187 ms | 401 ms | 333 ms | 0.8 to 6.3 s | 288 ms | 312 ms | 21 ms |

From the space-stats lines, per rebase: steps took 26% to 36% of the time
from the first step's start to the final step's end. That span leaves out
the final step's rest, so the share over whole step-and-rest cycles is at
most 25%. Every step rested: no step left more to copy than the least so
far, so the exception to the cap never applied.

Sizes at close (from `stat`):

| fs | live | apparent | allocated | apparent / live |
|---|---|---|---|---|
| ext4 | 666,661,464 | 667,085,184 | 666,673,152 | 1.00 |
| xfs | 718,429,840 | 1,448,895,160 | 720,814,080 | 2.02 |

On ext4 the tenth rebase renamed about 1 s before the close. On xfs the
tenth had run five steps when the close came; it had 306,916,336 segment
bytes left, more than the 256 MiB a close copies, so the close abandoned it
and did not rebase. Live bytes differ between the runs (666.7 MB
against 718.4 MB). In round 1 all four runs ended at 682,024,896. I don't
know the cause. My guess is that `live_bytes` counts the framing of a
freshly rebased file differently from one that has grown since, but that
is not checked.

Against the predictions:

1. Step and final-step pauses unchanged: refuted. They were about three
   times shorter than in round 1 (median 155 and 187 ms against about
   505 ms; longest final step 333 ms against 647 ms). The step code did
   not change between the rounds; only the final step's batching did (by
   reading the diff). The 64 MiB steps ran at about 350 to 430 MB/s here
   against about 130 MB/s in round 1, so I attribute the difference to the
   EBS volumes of these hosts, not to the cap. That is inferred, not
   measured. It means round 1's step times are not a noise floor for these.
2. A build takes about 4 times its pauses: held as a ratio. Builds spanned
   3 to 4 times the sum of their pauses, plus the final step's rest. The
   predicted about 20 s for 9 steps assumed round 1's 0.5 s steps. With
   0.15 s steps they took 6.1 to 6.3 s.
3. Bench at most about 1.5 s behind: held. 312 and 353 ms, against 3.5 to
   5.5 s in round 1. The longest `wal` call (288 and 403 ms) is about the
   longest step, as predicted. Shorter steps also help this result, so the
   cap's share of the improvement is not separated from the device's. The
   build share of 26% to 36% (and 100% in round 1) is the cap's own effect.
4. Rebases, drops, close: held on ext4 (10 rebases). On xfs 9 finished
   and the tenth was abandoned at close; none was skipped while writing.
   Close took 17 and 21 ms.
5. Apparent at close 1.2 to 1.4 times live: refuted both ways. It was 1.00
   on ext4 and 2.02 on xfs, so xfs also passes the "over 2" refutation by
   a little. The ratio is set by where the end falls in the rebase cycle:
   just after a rename it is 1.0, and just before one it is about 2 plus
   what was appended during the build. The xfs close was the second case,
   with a build too far from done for the close to finish it. Round 1's
   1.26 was one point in that cycle.

Open for the owner: a close during the first half of a build abandons it
and leaves the file at about twice live. Copying the remaining 307 MB at
these runs' rates would take under 1 s, but at round 1's 130 MB/s about
2.4 s, and the 256 MiB limit came from Gate 2's 172 to 221 MB/s.
