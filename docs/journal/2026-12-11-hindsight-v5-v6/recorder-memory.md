# What ran the hindsight hosts out of memory

The rerun's two c7i.xlarge hosts ran out of memory about 3 h into an 11 h
run. Shmem grew about 0.92 GB/h. This note names the writer and gives the
harness change that stops that growth, and what still grows. All runs are on the iop-aws SystemsLab
instance, context 01a2808f-5c9e-70ea-e595-c76375ad8908. Each is one
c7i.xlarge with PLAN "4h:ext4 15m:xfs", set 1, the rerun's binaries and
`memprobe.sh` sampling every 60 s (every 300 s in round 2).

## Measured

**The writer is SystemsLab's job-wide recorder.** In the control run
(01a2808f-79f0-719e-dcd6-daef38ef1c31), the agent is on 4241 as in the
rerun, with 1200 s of recording. On the host, `systemslab-runner` runs
`rezolus record --url http://0.0.0.0:4241 -o /tmp/<tmpdir>/metrics.rez
--interval 1000ms`. `/tmp` is a 3.8 GB tmpfs, so the recording is held in
memory. The probe found that this is the only process holding an open file
on a tmpfs that grew:

| at | metrics.rez on /tmp | Shmem | MemAvailable |
| --- | --- | --- | --- |
| 300 s | 176,889,856 B | 611 MB | 4.42 GB |
| 1140 s | 411,054,080 B (plus a 26.7 MB -wal) | 851 MB (at 1200 s) | 3.64 GB (at 1200 s) |

It grows about 1.0 GB/h. The uploaded artifact is 290,811,904 B for 1229 s
recorded. The rerun's set 2 artifact was 2,807,730,176 B for 10,991 s
recorded (0.92 GB/h). That matches that host's shmem growth of 3.28 GB minus
the 0.45 GB present at the start.

**The recording is large because of the loadgen's cgroup churn.** The
recorder records whatever agent answers on 4241. In the rerun and the
control, that was the harness's rezolus-v6main with task attribution. The
control recording has 103,462 `cgroup_syscall` series and 96,829
`task_cpu_usage` series. Of its 6,055 cgroup names, 6,036 are
`/loadgen/job-N`: the loadgen makes a cgroup per job, about 5 a second.
Each cgroup's series last tens of seconds. In the rerun's set 2 recording,
the per-cgroup syscall counts took 831 MB and the per-task CPU usage 747 MB.
A build job that recorded the host's own rezolus without this churn grew
about 43 MB/h (artifact 01a27ab7-a8af-7340-5bfe-6049b71f4809, 14,954,496 B
for 1256 s).

**Moving the harness's agent off 4241 is not enough.** Fix v1
(01a2808f-7abb-717c-7e59-87795802d339) put the harness's agent on 4251 and
left the host's rezolus service on 4241. The recording still grew from
33,964,032 B (60 s) to 357,457,920 B (1440 s), because the host's agent also
exports per-cgroup series. That run was cancelled at about 1500 s, once it
had shown this.

**A recorder-facing agent without per-cgroup series stops the growth.** Fix
v2 (01a280a7-d345-7103-f951-44a895851e25, `H_AGENT_PORT=4251`, 3360 s of
recording) stopped the host's service and ran a second rezolus-v6main on 4241
for the recorder, with `[defaults] cgroup_attribution = false` and
`[samplers.cpu_perf] enabled = false`. The harness's own agent, which every
hindsight process reads, kept `task_attribution = true` on 4251.

| at | Shmem | MemAvailable | AnonPages (10⁶ kB) | hindsight VmRSS, 10 summed (10⁶ kB) |
| --- | --- | --- | --- | --- |
| 300 s | 440 MB | 4.40 GB | 1.78 | 1.34 |
| 3300 s | 486 MB | 3.50 GB | 2.57 | 2.08 |

Shmem grew about 55 MB/h, against about 1.0 GB/h in the control. The
uploaded recording is 50,274,304 B for 3393 s. MemAvailable still fell
about 0.9 GB/h.

**Fix v2 changed what the arms record.** Its recorder-facing agent started
before the harness's agent and kept its other PMU samplers (cpu_branch,
cpu_dtlb). The harness's agent then logged `core PMU budget 5/cpu ... core
demand 6/cpu`, `sampler cpu_dtlb: not started — PMU budget exhausted` and
`31 healthy`, against `32 healthy` in the control, and every arm's dump has
112 tables against the control's 114. Fix v2's arm data is therefore not
comparable with the other runs'.

**Round 2: the harness's agent first and checked, the recorder's agent on
procfs only.** Run 01a2817a-b7fe-71c9-3a53-22c30bc1b619 (the harness as
committed with this note,
3360 s of recording, status 0, all ten dumps written) changes the harness
so that:

- the harness's agent starts first and alone, and run.sh stops before any
  hindsight starts if its log says `not started` or `PMU budget`, or its
  healthy count is not `AGENT_HEALTHY` (32 on c7i.xlarge, the control's);
- the recorder's agent has `[defaults] enabled = false` and only
  cpu_cores, memory_meminfo, memory_vmstat, filesystem, xfs_stats, tcp_mib
  and rezolus_rusage on: no BPF and no perf-event sampler;
- recording stops early, with the dumps still taken, if MemAvailable falls
  below `MIN_AVAIL_KB` (500,000 kB);
- the binaries are unpacked under /var/tmp and the downloaded tarball is
  deleted, so /tmp holds 19–24 MB instead of about 0.43 GB;
- each hindsight process's RSS is split into RssAnon, RssFile and RssShmem.

In that run the harness's agent logged `32 healthy, 6 unsupported, 0
degraded, 0 failed` and no PMU message (`crit=agentcheck ok=true`), and all
ten dumps have 114 tables, as in the control. The recorder's agent logged
`core PMU budget 3/cpu ... core demand 6/cpu` and `cpu_branch` and
`cpu_dtlb: not started`, then `7 healthy, 2 unsupported`: rezolus at
34b1e426 plans the PMU budget over every PMU sampler before it looks at
`enabled` (src/agent/mod.rs, the plan precedes the sampler loop), so a
disabled sampler can still be reported as starved. Seven healthy is the
seven samplers enabled; none of them opens a perf event. SystemsLab's
recording of that run has `cpu_cycles`, `cpu_dtlb_miss` and
`cgroup_syscall` series only from 00:51:09 to 00:51:21Z, while the host's
own rezolus still answered on 4241 before run.sh stopped it.

Memory in round 2, from SystemsLab's `memory_available` and
`memory_shmem` (1 s samples; the mean over the minute centred on each time,
t0 = 1797468684) and run.sh's `crit=proc` lines (sums over the ten
processes of the sample round that starts at each time; one round reads the
ten processes within about a second). The RSS columns are
/proc's kB divided by 10⁶, so 1 unit is 1.024 GB:

| at | MemAvailable | Shmem | hindsight RssAnon, 10 summed (10⁶ kB) | hindsight RssFile, 10 summed (10⁶ kB) |
| --- | --- | --- | --- | --- |
| 300 s | 5.49 GB | 21 MB | 1.110 | 0.244 |
| 1200 s | 5.06 GB | 22 MB | 1.509 | 0.244 |
| 1800 s | 4.97 GB | 23 MB | 1.575 | 0.244 |
| 3000 s | 4.53 GB | 25 MB | 1.961 | 0.244 |
| 3300 s | 4.61 GB | 25 MB | 1.940 | 0.244 |

- MemAvailable starts about 1.1 GB higher than in fix v2 (5.49 against
  4.40 GB at 300 s). Shmem accounts for 0.42 GB of that (440 MB in fix v2,
  the binaries, their tarball and the recording on /tmp; 21 MB here). The
  rest is not broken down: fix v2's probe did not split RSS.
- MemAvailable still falls: 0.88 GB from 300 s to 3300 s, about 1.06 GB/h;
  0.36 GB from 1800 s to 3300 s, about 0.87 GB/h.
- The decline is the hindsight processes' anonymous memory, which the
  kernel cannot reclaim: their RssAnon rises 0.83 × 10⁶ kB (0.85 GB) over 300–3300 s, while
  their RssFile stays at 0.244 × 10⁶ kB and Shmem grows 4 MB. The harness's agent
  stays at 109 MB anon throughout, and the recorder's agent never enters the
  probe's eight largest processes.
- The 15-minute arms grow as much as the 4-hour arms. Between the mean of
  the rounds at 1500–2100 s and the mean of those at 3000–3360 s, each 15m
  arm's RssAnon grew 26–58 MB and each 4h arm's 29–43 MB. Over the same
  span the 15m buffers hold a constant amount: `gate2bench live` reports
  about 380 segments and 11.0–11.3 MB of segment bytes at 1800, 2400 and
  3000 s for v5b-15m and v6main-15m. What grows in the 15m arms is not
  their window.

RSS sums here count one sample per process from the same run.sh round,
rounded to the nearest minute after t0. Earlier figures in this note (fix
v2: 1.34 × 10⁶ kB at 300 s) use the same method; a sum taken from samples
nearest a time in the probe's clock, which starts before t0, can differ.

About 0.43 GB of /tmp was in use before anything ran in the control and fix
v2: the unpacked binaries in /tmp/job/bin (about 310 MB) and the runner's
downloaded copy of the binaries tarball (94 MB). Round 2 moved both off.

## Inferred, not measured

- **What the hindsight processes' anon growth is.** Every arm, v5 and v6,
  records through the same metriken-recorder and metriken-storage writer
  (rezolus 34b1e426 locks metriken-storage 0.15.1; its `src/writer.rs` is
  the same as 0.15.0's). In that writer each long table's `GroupState`
  keeps `occupants: HashMap<String, u64>`, the occupant number of every
  series identity (`__uid__`, or the serialized labels) ever seen, and
  `described: HashSet<u64>` beside it. Entries are added when a new series
  first appears (writer.rs about lines 1228 and 1608 at
  metriken-recorder-v0.17.0) and nothing removes them: retention
  (`evict_before`) deletes rows on disk only, and new numbers are taken
  from `occupants.len()`. The harness's agent sends a new series for each
  loadgen cgroup and task; the control's SystemsLab recording held 103,462
  `cgroup_syscall` and 96,829 `task_cpu_usage` series for 1229 s, roughly
  590,000 new identities an hour for those two metrics alone. At about
  90 MB/h per process that is on the order of 150 B per identity, which
  fits a map entry keyed by a label string. This explains why the
  15-minute arms grow as much as the 4-hour arms. It is not shown: no heap
  profile was taken.
- **How long a run fits.** At round 2's rate, about 0.9–1.06 GB/h from
  4.61 GB at 3300 s, MemAvailable would reach the 0.5 GB abort at about
  5–5.5 h of recording, and an 11 h run does not fit. A 4.5 h run would end
  with roughly 1 GB left, if the 4-hour arms add little beyond this
  per-series growth while their windows fill; in round 2 they grew no
  faster than the 15-minute arms, but no run here passed 1 h.
- In the rerun's set 2, the agent's log ends at the starvation burst, and
  no hindsight stream reconnected afterwards. The agent probably hung or
  was killed. Nothing here shows which.

## metriken-storage 0.15.3: the writer forgets retired series

metriken-storage 0.15.3 (iopsystems/metriken#485) makes a writer with
retention forget long-table occupants whose rows retention has dropped.
This check asks whether, with every hindsight binary rebuilt against it,
each 15-minute process's RssAnon stops growing once its window has filled.
Context 01a2bdb7-008c-7093-523d-72a2c571e684 on the iop-aws instance. The
prediction was filed in its description before the first submission:

- expected: each 15-minute process has an RssAnon slope under 10 MB/h from
  1200 s to the end of the run;
- refuted if any 15-minute process grows more than 30 MB/h over that
  interval; 10 to 30 MB/h is partial.

The 4-hour processes are the control. Their window does not fill in 85
minutes, so retention drops nothing and they are expected to keep growing.

### Method

- Build 01a2bdbb-67b1-7119-6301-7d87f0eef73c: harness source 7b1656c,
  rezolus 34b1e426, rustc 1.101.0, `METRIKEN_STORAGE=0.15.3`
  (`cargo update -p metriken-storage --precise 0.15.3` in every rezolus
  build). Its log has `RESULT crit=metriken_storage_check want=0.15.3
  ok=true`, and `bin/metriken-storage-{v5,v6main,v6carry,v6cc}.txt` in its
  artifact all read `metriken-storage 0.15.3`.
- Run 01a2bdd1-b730-712d-6a93-1b1ac703a48c: one c7i.xlarge, PLAN
  "4h:ext4 15m:xfs", set 1, `RUN_S=5100`, `QUERY_S=60`, `AGENT_PORT=4251`,
  `SERIES="cgroup_syscall task_cpu_usage"`. Its binaries are the context
  artifact h-bins-ms0153.tgz. That file and the build's artifact have the
  same sha256, a2f0a999895a43aaa5d54d7ff9243c5b6d4f4808a2cd8ad3f75dc10522fa1319.
  The run's own output does not name the metriken-storage version.
- Slopes: `memslope.py run.log probe.log` on the run's out-set1.tgz, a
  least-squares fit of RssAnon (1 MB = 10⁶ B) against time over the
  `crit=proc` samples, one per process every 60 s. The script also prints
  a standard error of each slope corrected for lag-1 autocorrelation of the
  residuals (AR(1)), an approximate 95% interval of slope ± 2 SE, and the
  slope of each half of the kept samples. On synthetic series with a
  planted 20 MB/h slope, 66 samples and AR(1) noise of 5 MB, the interval
  covered the planted slope in 95% of 400 series at φ = 0, 91% at φ = 0.5
  and 88% at φ = 0.7; the SE therefore understates the spread by up to
  about 15% at the autocorrelations seen here (r1 up to 0.71). Without the
  correction the coverage was 73% and 59% at φ = 0.5 and 0.7. With 37
  samples the corrected interval covers less, about 84% at φ = 0.7; no SE
  from a 37-sample fit is quoted here.
- Positive control, not rerun: round 2 above, 01a2817a-b7fe-71c9-3a53-22c30bc1b619.
  It differs from this run in more than metriken-storage. It locked
  metriken-storage 0.15.1 (`src/writer.rs` is the same in 0.15.1 and
  0.15.2). Its binaries were built with rustc 1.100.1 from harness source
  2b50b07 (its `commit.txt`: `src 2b50b0752c66…`); its run scripts came
  from the source tarball dendro-src-e01711f.tgz. It recorded 3360 s, so
  its fit window was 1200–3360 s, 37 samples, against 1200–5100 s, 66
  samples, here. Its same-method slopes are 56 to 129 MB/h per 15-minute
  process.

### Measured

The run ended in `success` with status 0, `crit=agentcheck ok=true
healthy=32`, no `crit=abort` and no `crit=early_exit` line, and ten `crit=dump
ok=true`. Every process has `n=66` and `span_s=3900` in the fit.

Per-process RssAnon slope, 1200 s to the end of the run (`memslope.py
run.log`), in MB/h, with the AR(1)-corrected standard error, the
approximate 95% interval and the slope of each half (the second half
starts at 3181 s):

| process | slope | SE | 95% interval | first half | second half |
| --- | --- | --- | --- | --- | --- |
| v5a-15m | 11.9 | 2.8 | 6.2 to 17.5 | 3.6 | 18.8 |
| v5b-15m | 13.4 | 3.1 | 7.3 to 19.5 | 17.4 | 25.0 |
| v6carry-15m | 11.8 | 17.2 | −22.6 to 46.2 | 52.6 | 37.9 |
| v6cc-15m | 48.1 | 6.9 | 34.3 to 62.0 | 66.2 | 49.2 |
| v6main-15m | 46.9 | 5.9 | 35.0 to 58.7 | 42.4 | 37.1 |
| v5a-4h | 72.5 | 9.4 | 53.7 to 91.4 | 103.8 | 12.5 |
| v5b-4h | 66.7 | 6.3 | 54.2 to 79.2 | 79.5 | 23.2 |
| v6carry-4h | 60.8 | 8.2 | 44.5 to 77.2 | 97.3 | 75.3 |
| v6cc-4h | 57.6 | 6.6 | 44.5 to 70.7 | 67.8 | 17.7 |
| v6main-4h | 40.4 | 10.8 | 18.7 to 62.1 | 97.0 | 29.7 |

Against round 2 on matching windows: both fits have 37 samples over
2160 s from 1200 s (`memslope.py run.log` on 01a2817a's out-set1.tgz;
`memslope.py --to=3400 run.log` on this run), in MB/h:

| process | 0.15.3, 1200–3400 s | round 2 (0.15.1) | difference |
| --- | --- | --- | --- |
| v5a-15m | 7.6 | 129.1 | −121.5 |
| v5b-15m | 16.4 | 86.5 | −70.1 |
| v6carry-15m | 49.9 | 81.8 | −31.9 |
| v6cc-15m | 62.6 | 103.9 | −41.3 |
| v6main-15m | 50.5 | 56.3 | −5.8 |
| v5a-4h | 107.8 | 87.5 | +20.3 |
| v5b-4h | 85.8 | 67.5 | +18.3 |
| v6carry-4h | 82.9 | 86.8 | −3.9 |
| v6cc-4h | 75.5 | 87.8 | −12.3 |
| v6main-4h | 86.2 | 70.0 | +16.2 |

- The prediction is refuted. Two 15-minute processes, v6cc-15m and
  v6main-15m, grew more than 30 MB/h. v5a-15m, v5b-15m and v6carry-15m
  are in the partial band, 11.8–13.4 MB/h.
- RssAnon is not smooth. Over 1200–4600 s the 15-minute processes ranged
  (min to max): v5a-15m 146.6–171.1 MB, v5b-15m 144.2–177.5, v6carry-15m
  104.2–150.4, v6cc-15m 112.3–161.0, v6main-15m 106.6–156.6. The largest
  change between adjacent samples after 1200 s is 15–44 MB in each
  15-minute process and 17–53 MB in each 4-hour process. Over 2640–4600 s
  v6cc-15m stayed within 148.1–161.0 MB, while v6carry-15m and v6main-15m
  still dropped to about 107 MB.
- v6carry-15m sat at about 150 MB and was below 125 MB (down to about
  107 MB) in four stretches after 2900 s: 2940–3000, 3600–3720, 3840–4200
  and 4440–4560 s. The fit follows the drops, and its standard error is
  17.2 MB/h. Outside the drops its level matches v6cc-15m's and
  v6main-15m's: medians of 150, 152 and 150 MB over 3000–3400 s, and 167,
  184 and 170 MB at the last sample.
- From 4800 s to 5100 s every 15-minute process rose 7–20 MB (v5a-15m
  162.7 to 179.3 MB, v5b-15m 161.0 to 180.7, v6carry-15m 159.5 to 166.9,
  v6cc-15m 176.4 to 183.7, v6main-15m 156.6 to 169.5). Over the same
  interval the 4-hour processes changed by −1.1 to +11.3 MB.
- The slope of a 15-minute process depends on the window: from 2700 s
  (`--from=2700`) the five are 16.0–45.0 MB/h, and over 1200–4700 s
  (`--to=4700`) v6carry-15m is −3.8 MB/h while v6cc-15m and v6main-15m are
  42.4 and 45.0 MB/h. Only the 1200 s-to-end fit was filed.
- RssFile is flat in every process (slope 0.0 MB/h).
- The 4-hour control grew 40.4–72.5 MB/h over 1200 s to the end, but it
  slowed. Over 1200–3400 s (`--to=3400`) the 4-hour processes grew
  75.5–107.8 MB/h. From 3120 s to the end (`--from=3120`) they grew 12.2,
  23.0, 66.1, 19.2 and 27.0 MB/h (v5a, v5b, v6carry, v6cc, v6main), and
  the 15-minute processes grew 17.9, 24.0, 31.9, 47.4 and 36.2 MB/h over
  the same samples.
- MemAvailable (`probe.log`, every 300 s): 7.199 GB at 0 s, 5.223 GB at
  1200 s, 4.613 GB at 5100 s, a fall of 0.61 GB over 3900 s (about
  0.56 GB/h). AnonPages rose from 1.894 to 2.478 GB over the same span.
  Round 2 fell about 0.87 GB/h from 1800 to 3300 s, but that figure is from
  SystemsLab's `memory_available`, a different source.
- Series churn, from `gate2query series` on the dumps (`series.txt`). The
  4-hour dumps cover the whole recording:

  | dump | cgroup_syscall label sets | task_cpu_usage label sets | span_s | per hour |
  | --- | --- | --- | --- | --- |
  | v5a-4h | 434,741 | 411,191 | 5110 | 596,000 |
  | v6cc-4h | 434,571 | 411,031 | 5108 | 596,000 |
  | v5a-15m | 91,069 | 75,722 | 1195 | — |
  | v6cc-15m | 91,834 | 76,456 | 1051 | — |

  `cgroup_syscall` has 17 `op` values per cgroup: 25,573 distinct `__uid__`
  in v5a-4h, 5,357 in v5a-15m. The count on each archive had return code 0. The loop's
  glob also matched each dump directory's `snap.dendro`, which is not an
  archive, and those four calls panicked with return code 101. They are not
  counts. `run.toml` now globs `snap-*.dendro`. The control run 01a2808f-79f0-719e-dcd6-daef38ef1c31 had about
  590,000 new series an hour in the same two metrics. That figure came from
  SystemsLab's recording, not from a dump. The dumps give churn over the
  whole run only, not per interval.
- Host time: 1.91 instance-hours for the build and the run together
  (`systemslab context cost`).

### Inferred, not measured

- Noise floor for the comparison with round 2: v5a and v5b run one binary,
  and in round 2 their 15-minute slopes differ by 42.6 MB/h (129.1 against
  86.5). Taking that as the floor, the drops of v5a-15m and v5b-15m
  (−121.5 and −70.1 MB/h) are outside it. The drops of v6cc-15m,
  v6carry-15m and v6main-15m (−41.3, −31.9 and −5.8 MB/h) are within it
  and are indeterminate. The 4-hour differences (−12.3 to +20.3 MB/h) are
  within it too, as the fix predicts. Each side is one run, and the floor
  is one pair from one run.
- Within this run, v5a-15m and v5b-15m, which run the same binary, agree
  at 11.9 and 13.4 MB/h (standard errors about 3). v6cc-15m and v6main-15m
  are 48.1 and 46.9 (standard errors 6 to 7). v6carry-15m is 11.8 with a
  standard error of 17.2 and a 95% interval of −22.6 to +46.2: its RssAnon
  dropped from about 150 to about 107 MB in four stretches after 2900 s,
  and the fit follows the drops. Outside the drops its level matches
  v6cc's and v6main's.
  This run does not show v6carry differing from the other v6 arms.
- The 4-hour control separates from the 15-minute processes only over the
  first part of the window. Over 1200–3400 s the v5 15-minute processes
  (7.6 and 16.4 MB/h) are well below every 4-hour process (75.5–107.8).
  From 3120 s on, the 4-hour processes grew 12.2–66.1 MB/h and four of
  them no faster than the 15-minute process of the same arm. The filed
  description says a flat control would mean the growth had another cause
  or the workload did not churn identities. The second half of the run
  therefore carries no evidence for the fix: the run cannot tell whether
  churn fell after 3120 s, because churn was counted only over the whole
  run, or whether 4-hour growth slows for another reason. The contrast
  between lookbacks, and with it the in-run evidence for the fix, comes
  from 1200–3400 s, up to 57 minutes into the recording.
- Conclusion the evidence supports: the fix's effect is shown for the two
  v5 15-minute processes, by a drop against round 2 well outside the
  floor and small standard errors in this run. For the three v6 arms this
  run does not show an effect distinguishable from noise, and v6cc-15m and
  v6main-15m exceed the filed refutation line. The difference between v5
  and v6 rests on one run.
- The drops of 30 to 45 MB in RssAnon, and the rise in every 15-minute
  process and in AnonPages after about 4700 s, are not explained. Nothing
  in the run identifies the cause; the dumps start at 5100 s, after the
  last sample.
- Churn was comparable to the earlier control over the whole run (596,000
  against about 590,000 label sets an hour in the two metrics).

## metriken-storage 0.15.1 and 0.15.3 side by side

The check above compared a 0.15.3 run with an earlier 0.15.1 run that
differed in rustc and harness commit. This run puts both builds on one
host at once: does the 0.15.3 build's RssAnon stop growing after its
15-minute window fills, for v6cc and for v5? Context
01a2be70-a924-70b0-ad6b-c55200fc2c97 on the iop-aws instance.

### Filed before the first submission

The context description (created 2026-12-28T20:56:24Z) carries the
statistic and prediction. Statistic, per process: median RssAnon over the
last 30 minutes minus median RssAnon over 1200–3000 s, divided by the time
between the two windows' centres, in MB/h (1 MB = 10⁶ B).

- Expected: each 0.15.3 process under 10 MB/h; each 0.15.1 process above
  50 MB/h.
- Refuted for an arm if its 0.15.3 processes are not at least 30 MB/h below
  its 0.15.1 processes; cannot tell if the two processes of one build
  differ from each other by more than the difference between builds.
- Secondary: the least-squares slope from `memslope.py`, with its
  AR(1)-corrected standard error.

### Verdict by the filed criterion

From `python3 -I memdelta.py run.log` at commit 39fac5c, on run 2 of
experiment 01a2bea6-f66f-7158-4b72-474a17b694cf. One run; each floor is one
pair of processes in that run.

- v5: not refuted. The smallest 0.15.1 figure is 46.0 MB/h above the
  largest 0.15.3 figure (`gap_rule=met`), and the within-build floor
  (5.5 MB/h) is below the 49.4 MB/h difference of the build means
  (`floor_rule=ok`). The expected result was not met: v5a_153 is 12.6 MB/h,
  above the 10 MB/h line.
- v6cc: refuted by the filed rule. The gap is 28.6 MB/h, under 30
  (`gap_rule=failed`; `floor_rule=ok`, floor 7.3 MB/h against a 34.0 MB/h
  difference of means). The 0.15.3 processes still grew about 34 MB/h less
  than the 0.15.1 processes. The gap misses the 30 MB/h line by 1.4 MB/h,
  less than the within-build floor of 7.3 MB/h, so one run does not settle
  whether the true gap is above or below 30. Both 0.15.3 v6cc processes
  (21.5 and 18.0 MB/h) are above the 10 MB/h line.

Commit 82542b2 took the late window from 9000 s (run_s − 1800 s) in place
of each process's last sample minus 1800 s (9001.3 s here), as filed. That
admitted one more sample per process and moved v6ccb_151 from 50.2 to
48.4 MB/h and the v6cc gap from 28.6 to 26.9 MB/h. The script was changed
back in 39fac5c, after the data had been read; every `memdelta.py` figure
here is from 39fac5c.

### Method

- Builds, both from harness source 9647e4b, rezolus 34b1e426, rustc
  1.101.0: 01a2be70-c326-7156-5f3a-c5633b85f45e (`METRIKEN_STORAGE=0.15.1`)
  and 01a2be70-c3c9-7171-2a3b-c3b70eba23d9 (`METRIKEN_STORAGE=0.15.3`).
  Each log has `RESULT crit=metriken_storage_check want=<version> ok=true`.
  The run's `commit.txt` gives the same src, rezolus and rustc for both
  sets.
- Cancelled run 01a2be89-f28c-7122-8b85-0f0f139174d6 (HEAP=1, source
  dendro-src-9647e4b.tgz): a harness defect. At the first heap sample
  (600 s), the gdb `malloc_stats()` sampler added in 9647e4b exited 1 for
  every process, and all eight hindsight processes exited with status 135
  (SIGBUS) before the next check at 660 s. It was cancelled at 21:55Z; its
  run.log was not uploaded, and why the gdb call killed the processes is
  not known. HEAP=1 is a NO-GO until that is understood: the same call
  worked in each build's gdb check, so the check does not show it is safe
  in a run.
- Run 01a2bea6-f66f-7158-4b72-474a17b694cf, the one resubmission: HEAP=0,
  `SRC=dendro-src-2c54b3c.tgz`, `BINS=h-bins-ms0153.tgz`,
  `BINS2=h-bins-ms0151.tgz`, `BINS2_TAG=ms0151`, PLAN "15m:xfs",
  `RUN_S=10800`, `QUERY_S=60`, `AGENT_PORT=4251`, `AGENT_HEALTHY=32`,
  `SERIES="cgroup_syscall task_cpu_usage"`, one c7i.xlarge, eight
  15-minute processes: v5a/v5b and v6cca/v6ccb of each build
  (`ARMS="v5a_151=rezolus-v5-ms0151 v5a_153=rezolus-v5
  v6cca_151=rezolus-v6cc-ms0151 v6cca_153=rezolus-v6cc
  v5b_151=rezolus-v5-ms0151 v5b_153=rezolus-v5
  v6ccb_151=rezolus-v6cc-ms0151 v6ccb_153=rezolus-v6cc"`).
- SystemsLab started this experiment three times. Runs 0 (instance
  i-052fd9ac58b94091c, 21:56:17Z–23:41:22Z) and 1 (i-040e7dc545044cd9f,
  23:44:02Z–01:48:53Z) ended `spot_interrupted` and the server ran it
  again. Run 2 (i-00fa30403298a23ce, 2026-12-29 02:07:31Z–05:13:32Z) ended
  with the agent exiting and the job `complete`. Every figure here is from
  run 2. Its artifacts are run 2's own: the job log starts at 02:07:31Z
  with `attempt: 2` on host ip-172-31-12-39, the host the machine log
  assigned i-00fa30403298a23ce to at 02:07:31Z; run.log's `crit=host` names
  host=ip-172-31-12-39 and `crit=t0` is 02:07:57Z; the experiment has one
  out-set1.tgz; each process has 181 `crit=proc` samples from 0.4 s to
  10801.3 s, with no gap over 60.6 s.
- All eight processes were started by one loop in run.sh with no wait
  between them (pids 4703 to 4711), interleaved by build, and every one is
  in the first sample 0.4 s after t0; they share one host, one agent and
  one filesystem.
- Statistic script: memdelta.py at 39fac5c. The late window is each
  process's last sample minus 1800 s to its last sample, as filed; run_s
  from `crit=host` is used only to mark a process "short" when its last
  sample is before run_s − 60 s. It prints the two rules as separate
  fields and the verdict (`refuted` when the gap is under 30 MB/h;
  `cannot_tell` only when the gap is met and the floor exceeds the
  difference of means). It refuses a short process, a window under 28
  samples, an arm without two processes per build, and a log with more
  than one `crit=host` or `crit=t0`; it sorts samples by wall_ms and counts
  a repeated wall_ms once; it echoes `crit=early_exit` and `crit=abort` and
  withholds the verdict of an arm they name. Outside the filed statistic:
  the median over 5400–7200 s and the two segment rates, and, on its own
  line, `control_over_50`, a rule added after the run was designed (every
  0.15.1 process at least 50 MB/h); it does not qualify the verdict.
  `memdelta_check.py` runs it on synthetic series (plateaus with planted
  drops give within 2 MB/h of 0, ramps their planted rate, a persistent
  40 MB step at 4000 s gives 18.4 MB/h) and on 18 mutants, one rule changed
  in each; every mutant fails a check.

### Measured

Run 2 of 01a2bea6-f66f-7158-4b72-474a17b694cf, one run.

Validity: run.log ends `2026-12-29T05:09:15Z done`, with no `crit=abort`
and no `crit=early_exit`. `crit=agentcheck ok=true healthy=32 want=32`.
Eight `crit=dump ok=true`. Each process has 30 samples in 1200–3000 s and
30 in its late window, 9001.3–10801.3 s.

Version evidence, from run 2's job log and run.log:

- `crit=binset set=bins` (0.15.3): metriken-storage-v5.txt, -v6carry.txt,
  -v6cc.txt and -v6main.txt each `metriken-storage=0.15.3`;
  `crit=binset set=ms0151`: the same four files each
  `metriken-storage=0.15.1`.
- `crit=bin` sha256: rezolus-v5-ms0151 (v5a_151, v5b_151)
  d54dac1d8ef105a170b17207d683d5e0bc2d0917ca5a9f50948cca696dc91aa0;
  rezolus-v6cc-ms0151 (v6cca_151, v6ccb_151)
  6f41cfc2fd320eabcfb131f51ad103a10ff14e215b371c012d00fcd3c510c0a1;
  rezolus-v5 (v5a_153, v5b_153)
  bee4a0e070bd2a879db091b13776f951205cc51c3b2a16201aa94a564177c8db;
  rezolus-v6cc (v6cca_153, v6ccb_153)
  1e703e608ae95a7e9f7428bc158beb66367365290d74ec5e9866697eb6d91a06.

Filed statistic (`memdelta.py run.log` at 39fac5c), RssAnon medians in MB
and the difference in MB/h between window centres 2100 s and 9901.3 s:

| process | early median | late median | MB/h |
|---|---|---|---|
| v5a_151 | 171.4 | 298.5 | 58.6 |
| v5b_151 | 167.9 | 297.7 | 59.9 |
| v5a_153 | 156.7 | 184.1 | 12.6 |
| v5b_153 | 160.5 | 176.0 | 7.2 |
| v6cca_151 | 172.3 | 296.7 | 57.4 |
| v6ccb_151 | 153.1 | 261.8 | 50.2 |
| v6cca_153 | 121.7 | 168.3 | 21.5 |
| v6ccb_153 | 139.1 | 178.1 | 18.0 |

| arm | floor 0.15.1 | floor 0.15.3 | between builds (means) | min 0.15.1 − max 0.15.3 | expected_met |
|---|---|---|---|---|---|
| v5 | 1.2 | 5.5 | 49.4 | 46.0 | false |
| v6cc | 7.3 | 3.5 | 34.0 | 28.6 | false |

Each floor is one pair, one run.

Computed with the committed script, outside the filed statistic: medians
over 1200–3000 s, 5400–7200 s and the late window (MB), and the rates
between their centres (2100, 6300, 9901.3 s), in MB/h:

| process | early | middle | late | early to middle | middle to late |
|---|---|---|---|---|---|
| v5a_151 | 171.4 | 282.1 | 298.5 | 94.9 | 16.3 |
| v5b_151 | 167.9 | 276.6 | 297.7 | 93.2 | 21.1 |
| v5a_153 | 156.7 | 175.9 | 184.1 | 16.4 | 8.2 |
| v5b_153 | 160.5 | 176.1 | 176.0 | 13.4 | −0.1 |
| v6cca_151 | 172.3 | 256.1 | 296.7 | 71.8 | 40.6 |
| v6ccb_151 | 153.1 | 249.0 | 261.8 | 82.2 | 12.8 |
| v6cca_153 | 121.7 | 168.2 | 168.3 | 39.9 | 0.2 |
| v6ccb_153 | 139.1 | 168.5 | 178.1 | 25.2 | 9.6 |

Computed after the run from run.log's `crit=proc` lines, by no committed
script and outside the filed statistic: one step falls inside the middle
window. Between the samples at about 5700 s and 5760 s, RssAnon rose 40.1, 41.5, 42.3 and 41.7 MB in v5a_151,
v5b_151, v6cca_151 and v6ccb_151, and 0.0 MB in each of the four 0.15.3
processes. (In v5a_151 and v5b_151 the sample before it had fallen 16.7
and 17.2 MB.) Between about 2820 s and 2880 s, v5a_151, v5b_151 and
v6cca_151 rose 14.6, 13.6 and 14.8 MB; v6ccb_151 fell 22.0 MB in the same
interval, between rises of 41.3 and 38.9 MB, and the 0.15.3 processes
changed by 0.2, 0.0, 0.0 and −18.9 MB. Because the 5760 s step lies in the middle
window, the segment rates do not show that 0.15.1 growth is levelling
off.

Secondary, least-squares RssAnon slope from 1200 s to the end
(`memslope.py run.log probe.log`, 161 samples each), MB/h ± AR(1)-corrected
SE: v5a_151 55.0 ± 6.2, v5b_151 61.4 ± 7.2, v5a_153 13.9 ± 1.3, v5b_153
8.5 ± 1.2, v6cca_151 54.2 ± 3.0, v6ccb_151 53.8 ± 5.1, v6cca_153
19.8 ± 2.2, v6ccb_153 17.6 ± 2.3.

Private_Dirty per mapping class from smaps (`crit=smaps`, every 600 s, 4
samples per window, same statistic, `memdelta.py`), MB/h: anonymous
mappings v5a_151 60.6, v5b_151 61.0, v5a_153 11.9, v5b_153 7.5, v6cca_151
53.1, v6ccb_151 54.9, v6cca_153 22.1, v6ccb_153 18.3; `[heap]` 0.0 to 2.5,
with medians of 5.5 to 14.9 MB. These sums count the dirty private pages
of each mapping class (the anonymous-mapping medians are about 5 to 22 MB
below RssAnon's), so, like RssAnon, they cannot separate memory glibc
malloc keeps after a free from live allocations. This run has no live-heap
number: HEAP=0, and no `malloc_stats` data were recorded.

Churn: `crit=churn` every 600 s. The loadgen's `jobs_max` rose by 2996 to
3002 in each of the 17 intervals from 600 s to 10800 s. Kernel forks
(`/proc/stat processes`) rose by 68,702 to 70,053 per interval, except
80,233 in the interval ending at 3600 s. Both are measured at the load
generator and the host: cgroups created, and every fork on the host
including the harness's own. Neither counts the series the agent exported.

Label sets in each 15-minute dump (`series.txt`, `gate2query series`; each
dump finished in about 5 s, against the 900 s the step allows):
cgroup_syscall has 4813 to 4853 distinct `__uid__` per dump over dump spans
of 1064 to 1200 s (4.0 to 4.5 a second, against about 5 a second of new job
cgroups); task_cpu_usage has 72,760 to 73,493. The dumps cover only the
last window, so they do not show churn earlier in the run.

MemAvailable (`probe.log`, every 300 s, 37 samples from 0 to 10800 s):
minimum 4,442,568 kB, at 9900 s.

Host time: `systemslab context cost 01a2be70-a924-70b0-ad6b-c55200fc2c97`
gave 8.13 instance-hours ($0.59) on c7i.xlarge on 2026-12-29, against a
budget of 5.0. 1.20 instance-hours were spent before the resubmission
(two builds and the cancelled run); runs 0 and 1 of the resubmission held
instances for 3.83 h between them and recorded nothing used here; run 2
held its instance for 3.10 h. The overrun is the two spot interruptions.

### Inferred, not measured

- The 0.15.1 processes grew 50.2 to 59.9 MB/h by the filed statistic, not
  the 100 MB/h expected from the earlier runs. The segment rates fall from
  72 to 95 MB/h (early to middle) to 13 to 41 MB/h (middle to late), and
  the 0.15.3 rates from 13 to 40 MB/h to −0.1 to 9.6 MB/h, with churn
  steady (`jobs_max` per interval). The 0.15.1 drop is not evidence of
  levelling off: the 40 MB step at 5760 s, in every 0.15.1 process and in
  no 0.15.3 process, is inside the middle window, so it raises the early
  to middle rate and lowers the middle to late one. The run does not
  identify what allocates at that step.
- Hypothesis, not a finding: a hash table of series that 0.15.1 never
  shrinks resizes there. At about 5 new job cgroups a second (`jobs_max`),
  the count reaches 14,336 (7/8 of 16,384) near 2870 s and 28,672 (7/8 of
  32,768) near 5730 s, the load at which a hashbrown table (Rust's std
  `HashMap`) doubles. In the metriken-storage 0.15.1 source, the writer's
  per-group state for a long table holds `occupants: HashMap<String, u64>`
  (occupant number by identity) and `described: HashSet<u64>`, which are
  only inserted into; 0.15.3 adds `GroupState::forget_before`, which
  removes occupants not seen since the retention cutoff and shrinks the
  maps. One such cgroup table doubling at 28,672 entries adds only about
  1 to 3 MB (33 bytes a slot for `occupants` and 9 for `described`,
  without the strings), so 40 MB would need many of them. A per-task table
  is larger: at 458,752 entries (7/8 of 524,288) the same arithmetic gives
  about 22 MB net and 44 MB newly allocated. The earlier 4-hour dump had
  411,191 `task_cpu_usage` label sets over 5110 s, about 80 a second, and
  at that rate a per-task table reaches 229,376 and 458,752 entries near
  2850 s and 5700 s. This run's per-task rate was not measured over the
  whole run, and I have not counted the tables a process holds or their
  sizes. If the hypothesis holds, the next step would be near 11,400 to
  11,500 s, after this run ended, and this run understates the long-run
  0.15.1 growth.
- In the middle to late segment the two 0.15.1 v6cc processes differ by
  27.8 MB/h (40.6 against 12.8), more than the filed statistic's floor.
  Segment rates are noisier than the filed statistic and rest on one run.
- For v5, the result agrees with the earlier check: the 0.15.3 processes
  grow about 49 MB/h less than the 0.15.1 processes on the same host,
  outside a floor of 5.5 MB/h. For v6cc, the 0.15.3 processes grow about
  34 MB/h less, outside a floor of 7.3 MB/h, but the filed gap rule failed
  by 1.4 MB/h, within that floor. The 0.15.3 v6cc processes still grew 18
  to 22 MB/h by the filed statistic, and v6cca_153 grew 0.2 MB/h after the
  middle window.
- Spot placement: each of the three launches was spot with the reason
  "estimated duration 3496s within max_spot_duration 3600s". `systemslab
  infra estimate --help` says the duration is the median of completed runs
  with the same experiment name. The only completed run named
  `dendro-hindsight-v5-v6-set1-port4251` before this one was
  01a280a7-d345-7103-f951-44a895851e25; with this run added, `infra
  estimate` now reports 7329 s over 2 runs. The c7i tag has `market` and
  `max-spot-duration` unset, so the global `auto` policy and its threshold
  apply. No spec field that selects the market was found in the spec
  reference or `submit --help`: market and max-spot-duration are fields of
  the virtual tag. In run.toml the field that decides it is the
  experiment `name`, which selects the run history the estimate uses.
  Giving a long run its own name (for example with `{RUN_S}` in it) keeps
  short runs out of its estimate; I do not know what `auto` chooses for a
  name with no history. Only a tag with `market` on-demand is certain to
  avoid spot, and that is an operator change.

## For the next long run

- Keep `AGENT_PORT=4251` (run.toml's default) for any run longer than about
  2 h. `AGENT_PORT=4241` reproduces the old setup and its recorder growth.
- The run stops before any hindsight starts if the harness's agent is short
  of PMU counters or reports a healthy count other than `AGENT_HEALTHY`.
  Set `AGENT_HEALTHY` from a run on the same host class with one agent.
- The recorder's series now leave out per-cgroup and per-task detail, CPU
  usage (a BPF sampler) and every perf counter. Memory, vmstat, filesystem,
  xfs, TCP MIB, core counts and the recorder agent's own rusage remain.
- The recorder's agent runs no BPF program and opens no perf event, so it
  takes no PMU counter from the harness's agent. It does log
  `not started — PMU budget exhausted` for samplers it has disabled, which
  is rezolus planning the budget before it checks `enabled`; run.sh checks
  only the harness's agent's log.
- The hindsight processes' memory still grows with every new series the
  agent sends. Under this loadgen that was about 1 GB/h for the ten of them
  on metriken-storage 0.15.1, and MemAvailable fell about 0.56 GB/h on
  0.15.3 (01a2bdd1-b730-712d-6a93-1b1ac703a48c). The
  `MIN_AVAIL_KB` abort makes a host that runs short stop recording, dump,
  and upload instead of being cut off.
- Do not set `HEAP=1` (01a2be89-f28c-7122-8b85-0f0f139174d6: all eight
  processes exited with SIGBUS at the first gdb `malloc_stats()` sample).
- 01a2bea6-f66f-7158-4b72-474a17b694cf, a three-hour run under an
  experiment name whose one earlier completed run was short, was placed on
  spot each time and ran three times (two spot interruptions); see the side
  by side section above.
