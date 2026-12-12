---
status: resolved
opened: 2026-12-11
updated: 2026-12-12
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
- The 8 processes contended for 4 vCPUs, twice I3's load. CPU and RSS were
  measured under that contention.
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
| Q1 warm time / peak RSS | 0.96 / 0.99 | 0.98 / 0.99 | time 0.03 / 0.02; RSS 0.04 / 0.01 |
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

## Verdict against the owner's rule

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

## Open

- v6 allocates more on xfs than on ext4: 63 vs 51 MB at 15 minutes. It also
  writes 2.7x the bytes on xfs (2990 vs 1121 MB/h, `/proc/pid/io`), while v5
  is the same on both. Not explained. One candidate is xfs speculative
  preallocation around punched ranges; this has not been measured.
- Why Q2's peak RSS is higher on v6 at 15 minutes and lower at 4 hours.
- Whether the CPU ratio holds without 2x CPU oversubscription.
