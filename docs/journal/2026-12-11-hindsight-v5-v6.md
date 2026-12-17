---
status: resolved
opened: 2026-12-11
updated: 2026-12-16
---

# A hindsight buffer on v5 and v6: size, write cost and query cost

Question: for a `rezolus hindsight` rolling buffer, is v6 cheaper than v5
to write (CPU, memory) and to query (wall time, peak RSS), and how much
larger is it? Asked at a 15-minute and a 4-hour lookback.

The owner's rule, on v6 allocated / v5 allocated:
- at most 1.25x: acceptable;
- 1.25x to 1.5x: acceptable only if v6 is cheaper to write (CPU and memory)
  and to query (faster, and less peak RSS for the same query);
- above 1.5x: the owner weighs it if v6 is cheaper to write and to query;
  otherwise not acceptable.

For the rerun the owner added a rule for 4 hours on ext4. If v6 with the
time-ordered copy is above 1.5x v5 over a full rebase cycle, hindsight goes
back to v5 or a v5-shaped design.

Two runs are recorded here. The rerun (2026-12-15) comes first and
supersedes the first run's verdicts. The first run (2026-12-11) follows,
with its claims corrected in place.

## Rerun (2026-12-15): v5, v6 main, v6 + carry, v6 + carry + time-ordered copy

### Method

- Arms. The dendro build linked into rezolus 34b1e426 is the one thing
  that varies:
  - v5a and v5b: dendro 3dc5c1b plus Gate 2's v5 patch;
  - v6main: fdbf0fc, main before the time-ordered copy;
  - v6carry: the carry change (FORMAT §10.4 carry at this scale) as
    reviewed, before it merged in #143;
  - v6cc: main at f441cb4, with the time-ordered copy (#142), merged with
    that carry change. build.sh fetches it and checks the merged tree.
  - Every v6 arm carries v6-head.patch.
- Hosts. Two EC2 c7i.xlarge hosts (sets 1 and 2), each running both
  lookbacks at once: the five 4-hour buffers on an ext4 loop filesystem
  and the five 15-minute buffers on an xfs one. That is 10 hindsight
  processes per host.
- Runs. Each host recorded for 11 h (39,600 s), then dumped each buffer
  and ran Q1, Q2 and R1 on it: once cold, and three times warm, using the
  median of the warm trials.
- Experiments, in SystemsLab context 01a27a85-1350-706d-add1-ecfc6ad4c30c:
  - build 01a27a85-5015-7199-4b3d-10cae87e4296;
  - set 1 01a27b26-deb1-71ca-a6e2-02f6cf0a859a;
  - set 2 01a27b26-df7b-71c7-5454-af09971e64e1.
- Two earlier 16 h runs, 01a27acf-8f32-71d3-66ff-ccff7c6b4515 and
  01a27acf-8fe5-71f1-890c-8b48611e65d7, were cancelled before any result
  because of the 12 h job limit.
- The prediction is in the context's description and was written before
  any run.
- Numbers come from analyze.py. The whole run: `python3 -I analyze.py
  set1/run.log --until=10801 set2/run.log`. Before the memory squeeze
  (below), per host: `analyze.py --until=10201 set<n>/run.log`. After it,
  set 1: `analyze.py --from=13800 set1/run.log`. `--from` starts the
  steady window later; it was added to split the run at the squeeze.
  `--from` does not scope HWM: the HWM figures after the squeeze, and at 4
  hours, are each process's peak over the whole run, and before the
  squeeze its peak up to 10,201 s.
- The size headline is mean allocated over whole rebase cycles, against v5
  over the same samples. The A-vs-A floor is computed over the same
  samples.

### What ran

- Both runs succeeded with status 0. All 20 dumps were written and every
  query exited 0, except as noted below.
- Set 2 lost its recording at about 11,024 s. Every hindsight process's
  stream from the agent ended between 11,024 and 11,048 s and never
  reconnected, so every set 2 buffer froze there.
  - Set 2's 4-hour arms have no data in the steady window (from 15,000 s)
    and are void.
  - Its 15-minute arms are used from 1,800 to 10,801 s.
  - Its queries ran on the frozen dumps. They are left out of every ratio.
  - On those dumps, Q1 cold's first attempt ran out of memory in
    `/cgroups` on all five 4-hour arms. The retry without that section
    passed.
- Both hosts ran out of memory at about 11,000 s (SystemsLab
  `memory_available`: 0.66 MB on set 1 and 0.25 MB on set 2). Set 1's
  streams came back within seconds.
  - Measured on set 2: shmem jumped from 15.9 MB to 453 MB in the first
    33 s, then grew about 0.93 GB/h to 3.28 GB, while the 10 hindsight
    processes held 3.0 GB of RSS. SystemsLab's own recording ended, and
    its artifact was uploaded, at that moment on both hosts.
  - The first run's recording also ends at 11,668 s.
  - Inferred: SystemsLab's recorder filling the host's tmpfs. Not
    confirmed. A follow-up was filed.
- The squeeze split the run into two regimes. After it, on set 1, the
  agent sent fewer series (v5's median live rows fell from about 6,800 to
  4,300 to 4,900), and v5's `-wal` file stepped up in both lookbacks and
  stayed there (4 hours: 13.7 and 11.4 MB at 10,200 s, 22.9 and 24.0 MB
  from 11,400 s; 15 minutes: means of 11.2 MB before and 17.3 MB after).
  The 4-hour v5 baseline fell from 232 MB at 15,000 s to 186 MB at
  27,600 s, then stayed flat. Results are given before the squeeze (1,800 to
  10,200 s, 15 samples on each host; set 2's last is at 10,201 s) and
  after it (13,800 to 39,600 s, set 1 only). The 4-hour window, from
  15,000 s, lies wholly after it.
- Set 2's v5b `-wal` is 21.3 MB allocated at 10,201 s, but 13.0 MB
  apparent: the extra 8.3 MB is blocks beyond EOF on xfs, not the `-wal`
  step, which on set 2 shows from 11,400 s. So that sample is kept in the
  before window. It raises set 2's v5a-v5b floor on the max to 0.24.
- Set 2's 4-hour dumps hold 3 h 3 m 38 s to 3 h 3 m 40 s of metrics and
  its 15-minute dumps 24 m 40 s to 24 m 42 s.

### Results

4 hours, ext4, set 1 only (one run per arm):

| arm | rebases (s) | whole cycles in window | cycle mean vs v5 | cycle max vs v5 | last sample vs v5 |
|---|---|---|---|---|---|
| v6cc | 4729, 16159, 26092, 35980 | 2 | 160.2 vs 199.2 MB, 0.80x | 0.81x | 0.80x |
| v6carry | 4728, 19425, 33938 | 1 | 248.2 vs 195.0 MB, 1.27x | 1.44x | 1.10x |
| v6main | 18023, 32738 | 1 | 283.1 vs 197.7 MB, 1.43x | 1.60x | 1.31x |

- The floor over the same samples is at most 0.010.
- No arm skipped a rebase.
- v6cc's allocated at every sample in the window was 0.76x to 0.86x v5's.
  Its peak, 184.6 MB, is below v5's level of 186 to 233 MB.
- The v5 baseline includes the `-wal` step from the squeeze. Taking out
  a step of 7.8 to 10.9 MB gives about 0.84x for v6cc, 1.34x for v6carry
  and 1.50x for v6main. That is arithmetic, not a measurement.

15 minutes, xfs, mean allocated against v5, per regime and per host:

| window | v6main | v6carry | v6cc | floor |
|---|---|---|---|---|
| before the squeeze, set 1 | 1.82 | 1.28 | 1.27 | 0.02 |
| before the squeeze, set 2 | 1.80 | 1.25 | 1.10 | 0.07 |
| after the squeeze, set 1 | 1.57 | 1.09 | 1.00 | 0.00 |
| minus beyond-EOF, before, set 1 / set 2 | 1.47 / 1.44 | 0.93 / 0.91 | 0.82 / 0.75 | 0.02 / 0.05 |
| minus beyond-EOF, after, set 1 | 1.23 | 0.74 | 0.63 | 0.00 |

- An earlier version of this entry cut set 2 at 10,200 s, which dropped
  its sample at 10,201 s and left 14 samples: 1.83, 1.27 and 1.11
  (floor 0.06). The verdict is the same either way.
- This entry first gave whole-run means over the two hosts (v6main 1.69,
  v6carry 1.19, v6cc 1.08). Those mix the two regimes and are not used
  for the verdict.
- After the squeeze, v5's allocated stayed at 38 to 39 MB while its live
  bytes fell from about 20 to 15 MB: its larger `-wal` made up the
  difference. The v6 arms have no `-wal`, so their ratios to v5 fell.

- Each v6 buffer on xfs carries 12 to 18 MB beyond EOF on average. The
  amounts at each sample are 8, 16, 32 or 64 MiB, flagged unwritten. v5
  on the same filesystem carries 0.0 to 1.0 MB. No v6 buffer on ext4 has
  any. Inferred: xfs speculative preallocation. v6's own `fallocate`
  (16 MiB, `space::CHUNK`) applies only to copies; a live writer extends
  with written zeros.

Write and query cost, v6 against v5:
- Process CPU: 0.21x to 0.24x at 15 minutes and 0.17x to 0.18x at 4
  hours, every v6 arm, in every regime. Floor 0.01.
- RSS mean: 0.90x to 1.00x. v6cc on set 1 before the squeeze is 1.00x,
  with HWM 1.04x.
- Set 1 queries:
  - Q1 process wall: 0.86x to 0.90x cold and 0.95x warm at 15 minutes;
    0.90x to 0.92x cold and 0.98x to 0.99x warm at 4 hours.
  - Q2: 0.27x to 0.66x.
  - Cold open: 0.01x to 0.08x.
  - Q1 peak RSS is equal. Q2 peak RSS is 1.19x to 1.22x at 15 minutes
    (+1.8 MB) and 0.55x to 0.57x at 4 hours.
- The 10 hindsight processes used 0.47 vCPU of 4 on set 1. The 20-minute
  smoke run measured 0.41.

The carry change, v6carry against v6main:
- Allocated: 0.69x to 0.71x at 15 minutes in every regime, and 0.90x at 4
  hours.
- CPU 0.98x to 1.01x. RSS mean at 15 minutes 1.03x to 1.05x, against an
  A-vs-A floor of 0.01 to 0.02, so above the floor; 1.01x at 4 hours.
  HWM 1.00x to 1.11x.
- Q1 time and peak RSS are within 2%.
- With the copy as well (v6cc), allocated at 4 hours is 0.57x v6carry's.
- No arm had the copy without carry.

Predictions:
- v6cc at or below about 1.1x at 4 hours: held, 0.80x. The order v6main >
  v6carry > v6cc held.
- The 15-minute v6carry and v6cc figures without beyond-EOF are at most
  1.25x: held in both regimes (before: v6carry 0.93 and 0.96, v6cc 0.82
  and 0.79; after: 0.74 and 0.63).
- CPU at most 0.3x, RSS within the floor or below, and v6carry within 10%
  of v6main and v6cc: held.
- Q1 at or below v5: held.
- v6carry within 5% of v6main and v6cc on Q1, Q2 and their peak RSS:
  refuted on Q2 time. Against v6main, Q2 cold is 0.46x at 15 minutes
  (floor 0.08) and 0.92x at 4 hours (floor 0.03); against v6cc, 0.52x at
  15 minutes. Q2 warm is 0.91x against both at 15 minutes (10 vs 11 ms, at
  the timer's 1 ms resolution). Cold is one trial per arm. In every case
  v6carry was faster. Q1 and the peak RSS of both are within 5%. An
  earlier version of this entry said Q2 cold at 15 minutes was the only
  exception; that was wrong.
- No skipped rebases: held.

### Verdict against the owner's rules

- 4 hours, ext4: v6cc is 0.80x v5 over two whole cycles, and 0.76x to
  0.86x at every sample; about 0.84x with v5's `-wal` step taken out. The
  owner's rule is not triggered for v6cc. This rests on one host, after
  the squeeze.
- 15 minutes, xfs:
  - Before the squeeze, v6carry is 1.28x and 1.25x on the two hosts, and
    v6cc 1.27x on set 1: on the 1.25x line. In the 1.25x to 1.5x band the
    rule requires lower query peak RSS, and Q2's peak RSS is 1.19x to
    1.22x v5's. Whether they are acceptable is the owner's call. This
    entry first called them acceptable at 1.19x and 1.08x; that is
    withdrawn.
  - After the squeeze, on set 1, v6cc (1.00x) and v6carry (1.09x) are
    within 1.25x.
  - v6main (1.82x and 1.80x before, 1.57x after) is above 1.5x and needs
    the owner's judgement. It is cheaper to write and faster to query,
    but its Q2 peak RSS is 1.8 MB higher.
- The carry change cuts allocated by about 30% at 15 minutes and 10% at 4
  hours, at equal writer CPU and Q1 cost, but with 3% to 5% more mean RSS
  at 15 minutes, above the floor. Whether it merges is the owner's
  decision. Its gain on top of the copy was not isolated.

### Owner's decisions (2026-12-16)

- The 15-minute buffer with the carry change and the time-ordered copy is
  accepted, though on set 1 before the squeeze it is 1.27x, inside the
  band where the rule asks for lower query peak RSS. Before the squeeze
  the allocation beyond EOF accounts for all of its excess over v5
  (0.75x and 0.82x v5 without it; 0.63x after the squeeze). It costs
  0.17x to 0.24x v5's writer CPU and queries as fast or faster. Above v5
  are Q2's peak RSS (about 1.2x), and on set 1 before the squeeze its
  writer HWM (1.04x, with mean RSS equal to v5's).
- The carry change is merged (#143), so main is now the v6cc build.
- A confirming 4-hour run on a second host, with an xfs `allocsize=64k`
  arm, follows once the shmem growth below is found.

### Open

- What grows the host's shmem by about 1 GB/h on these runs. It ended
  SystemsLab's recording on both hosts, and set 2's agent stream with it.
- The 4-hour result on a second host, and a run without the squeeze.
- Why every arm's mean RSS roughly doubled after the squeeze (15
  minutes: about 230 to 260 MB before, 435 to 470 MB after).
- Whether xfs speculative preallocation is the whole beyond-EOF amount.
  An `allocsize` mount would test it.

## First run (2026-12-11): v5, v6 b5f87cd, v6 67cd656

The harness, build spec and analyzer are in
[2026-12-11-hindsight-v5-v6/](2026-12-11-hindsight-v5-v6/). The full
write-up, with every per-arm number, is in the project's experiment notes.

## Method

- Arms. The dendro build linked into rezolus 34b1e426 is the one thing that
  varies:
  - v5a and v5b: dendro 3dc5c1b plus Gate 2's v5 patch. Two copies, for
    an A-vs-A floor.
  - v6main: b5f87cd.
  - v6fix: 67cd656, which adds the 1 MiB post-retention reclaim threshold
    from [2026-12-11-retention-reclaim](2026-12-11-retention-reclaim.md).
  - Both v6 arms carry v6-head.patch.
- The rezolus binaries' crate sets differ only in dendro and `crc32c
  v0.6.9` (v6 only). This is from the build log of SystemsLab experiment
  01a26718-cb19-7137-08ef-85331bd3d121.
- Each arm ran at both lookbacks: 8 `rezolus hindsight` processes per host
  against one agent at 1 s, with loadgen as Gate 2's I3.
- Hosts: four EC2 c7i.xlarge (4 vCPU, kernel 6.12.111), two on ext4 and two
  on xfs. The four runs are experiments:
  - 01a26747-1982-71f2-d793-97d8ef7526fd (ext4)
  - 01a26747-1a31-713c-4859-5eea1aa283b3 (ext4)
  - 01a26747-1aca-71ad-e246-58dbbc0d2193 (xfs)
  - 01a26747-1b7d-71df-9ce5-cd2df3abd9da (xfs)
- 8 processes shared 4 vCPUs. This entry first said that was twice I3's
  load. That was wrong. The first run's per-arm process CPU-s/h, from the
  first version of the project's experiment notes (15 minutes 271.4 +
  270.7 + 63.4 + 62.0, 4 hours 365.6 + 365.1 + 67.7 + 67.2), sums to
  about 1,533 CPU-s/h per host, or 0.43 vCPU for the 8 processes. A later
  correction here said 1.2 to 1.5 vCPU; that probably counted the whole
  host, loadgen and agent included, and was also wrong.
- Each host recorded for 7 h. Each process then dumped its buffer, and Q1
  (dashboard sections), Q2 (one histogram query) and R1 (open and catalog)
  ran on each dump, once cold and three times warm.
- All four runs succeeded. All 32 dumps were written, all 384 query
  measurements exited 0, and no Q1 section ran out of memory.
- Prediction: written in the SystemsLab context description before the
  first run.
- Numbers: `python3 analyze.py */run.log`. Each is the mean over the four
  hosts. Ratios are per host and given as mean [min, max]. The floor is
  |v5a - v5b| / v5.
- The smoke run was 01a26732 (ext4, set 0).

## Results (v6fix / v5)

| | 15 min | 4 h | largest floor, 15 min / 4 h |
|---|---|---|---|
| allocated, mean | 1.55 [1.36, 1.78] (57.1 vs 37.0 MB) | 1.21 [1.17, 1.28] (243.4 vs 200.7 MB) | 0.08 / 0.03 |
| allocated, mean on ext4 / on xfs | 1.36 / 1.74 | 1.17 / 1.25 | |
| allocated, max | 2.17 [1.85, 2.48] | 1.42 [1.26, 1.79] | 0.09 / 0.03 |
| process CPU-s/h | 0.23 | 0.18 | 0.01 |
| dendro-writer thread on-CPU | 0.16 | 0.14 | 0.01 |
| RSS mean | 0.95 | 0.97 | 0.02 / 0.03 |
| VmHWM | 0.96 [0.91, 1.05] | 0.98 [0.95, 1.01] | 0.03 / 0.04 |
| Q1 warm time (sum of section times) / peak RSS | 0.96 / 0.99 | 0.98 / 0.99 | time 0.03 / 0.02; RSS 0.04 / 0.01 |
| Q1 process wall, cold / warm | 0.84 / 0.95 | 0.93 / 0.98 | |
| Q2 warm time / peak RSS | 0.53 / 1.21 (11.0 vs 20.8 ms; 10.4 vs 8.6 MB) | 0.46 / 0.57 | time 0.05 / 0.02; RSS 0.02 / 0.01 |
| Q2 cold time | 0.38 | 0.63 | 0.12 / 0.02 |
| R1 cold open | 0.08 (14 vs 174 ms) | 0.01 (17 vs 2208 ms) | 0.35 / 0.06 |

Additional measurements:
- Segment bytes are equal in the two formats.
- v6 additionally keeps 29 to 32 MB of live row records at 15 minutes and
  33 to 42 MB at 4 hours.
- Dumps are about the same size in both formats: 10.5 to 10.9 MB at 15
  minutes, and 132 to 143 MB at 4 hours.

Control, v6main against v6fix at 15 minutes:
- Index bytes appended fell from 500.5 to 130.1 MB/h (3.9x). Total
  appended fell from 938 to 560 MB/h.
- Live bytes (0.99 [0.98, 1.01]) and allocated (1.02) moved by about the
  floor.
- Q1 warm differs by at most 3.6% on one host, against a largest v5 spread
  of 3%. The other three hosts are within the floor.

Predictions:
- 15-minute v6fix allocated within 1.25x: refuted (1.55x). The filed
  refutation, above 1.5x after the floor, is met on xfs and on the
  all-host mean, and not on ext4.
- 4-hour allocated within 1.5x: held on the mean (1.21x). On the max it
  was exceeded on one xfs host (1.79x).
- CPU lower than v5 by more than the floor: held.
- RSS within 1.25x: held.
- Warm Q1 and Q2 equal: refuted, because v6 is faster.
- Cold R1 and cold Q1 faster: held. Cold Q1 at 4 hours (0.98x) is within
  the largest floor.
- Q1 and Q2 peak RSS equal: refuted for Q2, which is higher on v6 at 15
  minutes and lower at 4 hours.
- The local replay's 330 MB at 4 hours was not reproduced: the runs
  measured 243 MB.

## Verdict against the owner's rule (superseded by the rerun)

Corrections, from a method review of this run:
- **The 4-hour verdict below does not hold.** The window (15,000 to
  25,200 s) held only the first part of one rebase cycle of about 4.5 h,
  and allocated was still rising at its end: ext4 set 1 went from 199 to
  273 MB. The last-sample v6fix / v5 ratios were 1.49 and 1.53 on ext4,
  and 1.52 and 1.59 on xfs. The rerun measured whole cycles.
- **The xfs excess is blocks beyond EOF.** They account for about 13 MB
  at 15 minutes. The 1.79x 4-hour max is one sample with 134.7 MiB beyond
  EOF. `write_bytes` counts dirtied pages, not device writes.
- **The 15-minute gap is mostly-dead tick records kept whole.** Those
  records total 28.8 to 31.6 MB and hold 6.6 to 8.6 MB of live rows. The
  carry change addresses this.
- **"Q1" times below are sums of section times.** Process wall times are
  in the table above.
- The R1 warm median used the first trial three times.

This uses the mean allocated size; the rule does not say mean or max.

At 15 minutes, v6 is 1.55x overall and 1.74x on xfs, which needs the
owner's judgement.
- Size cost: about 20 MB per buffer (27 MB on xfs).
- Gains: CPU down 77%, Q2 about 2x faster, cold open 13x faster, Q1 4 to
  6% faster.
- v6 is not cheaper on query peak RSS. Q1 ties, and Q2 is 1.8 MB (21%)
  higher.
- On a strict reading of "less peak RSS for the same query", that makes
  the 15-minute case not acceptable. That includes ext4 at 1.36x.
- The owner decides whether a 1.8 MB Q2 increase counts.

At 4 hours, v6 is 1.21x overall and 1.17x on ext4, which is acceptable.
- On xfs the mean is 1.25x, with one host at 1.28x. Every band condition
  holds there, but the mean-RSS gain (3%) is at the edge of the floor.
- If the rule is read on the max, xfs is 1.57x and needs the owner's
  judgement.

## Open (first run)

- v6 allocates more on xfs than on ext4: 63 vs 51 MB at 15 minutes.
  Answered by the review and the rerun: blocks beyond EOF, inferred to be
  xfs speculative preallocation.
- Why Q2's peak RSS is higher on v6 at 15 minutes and lower at 4 hours.
  Still open; the rerun shows the same thing.
