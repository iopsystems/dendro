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
  `crit=proc` samples, one per process every 60 s.
- Positive control, not rerun: round 2 above, 01a2817a-b7fe-71c9-3a53-22c30bc1b619.
  It differs from this run in more than metriken-storage. It locked
  metriken-storage 0.15.1 (`src/writer.rs` is the same in 0.15.1 and
  0.15.2), was built with rustc 1.100.1 from harness source e01711f, and
  recorded 3360 s, so its fit window was 1200–3360 s (36 samples) against
  1200–5100 s (66 samples) here.

### Measured

The run ended in `success` with status 0, `crit=agentcheck ok=true
healthy=32`, no `crit=abort` and no `crit=early_exit` line, and ten `crit=dump
ok=true`. Every process has `n=66` and `span_s=3900` in the fit.

Per-process RssAnon slope, 1200 s to the end of the run (`memslope.py
run.log`), in MB/h. The round-2 column is the same method on
01a2817a's out-set1.tgz over 1200–3360 s. The middle column is this run
cut to the round-2 window (`memslope.py --to=3360 run.log`):

| process | 0.15.3, 1200–5100 s | 0.15.3, 1200–3360 s | round 2 (0.15.1), 1200–3360 s |
| --- | --- | --- | --- |
| v5a-15m | 11.9 | 7.2 | 129.1 |
| v5b-15m | 13.4 | 17.2 | 86.5 |
| v6carry-15m | 11.8 | 50.7 | 81.8 |
| v6cc-15m | 48.1 | 63.7 | 103.9 |
| v6main-15m | 46.9 | 49.3 | 56.3 |
| v5a-4h | 72.5 | 106.7 | 87.5 |
| v5b-4h | 66.7 | 84.0 | 67.5 |
| v6carry-4h | 60.8 | 90.2 | 86.8 |
| v6cc-4h | 57.6 | 75.2 | 87.8 |
| v6main-4h | 40.4 | 88.8 | 70.0 |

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
- From 4800 s to 5100 s every 15-minute process rose 7–20 MB (v5a-15m
  162.7 to 179.3 MB, v5b-15m 161.0 to 180.7, v6carry-15m 159.5 to 166.9,
  v6cc-15m 176.4 to 183.7, v6main-15m 156.6 to 169.5). Over the same
  interval the 4-hour processes changed by −1.1 to +11.3 MB.
- The slope of a 15-minute process depends on the window: from 2700 s
  (`--from=2700`) the five are 16.0–45.0 MB/h, and over 1200–4700 s
  (`--to=4700`) v6carry-15m is −3.8 MB/h while v6cc-15m and v6main-15m are
  42.4 and 45.0 MB/h. Only the 1200 s-to-end fit was filed.
- RssFile is flat in every process (slope 0.0 MB/h).
- The 4-hour control kept growing, 40.4–72.5 MB/h.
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
  counts. The control run 01a2808f-79f0-719e-dcd6-daef38ef1c31 had about
  590,000 new series an hour in the same two metrics. That figure came from
  SystemsLab's recording, not from a dump.
- Host time: 1.91 instance-hours for the build and the run together
  (`systemslab context cost`).

### Inferred, not measured

- The 4-hour processes give a noise floor for the round-2 comparison,
  because the fix predicts no change in them. Over the same 1200–3360 s
  window they differ from round 2 by −12.6 to +19.2 MB/h. The 15-minute
  differences over that window are −122 (v5a), −69 (v5b), −40 (v6cc), −31
  (v6carry) and −7 MB/h (v6main). Only v6main's is within the floor. Each
  side is one run.
- The fix removed most of the growth in v5a-15m, v5b-15m and v6carry-15m.
  v6cc-15m and v6main-15m still grow about 47–48 MB/h. The arms run the
  same metriken-storage, and their dependencies differ only in dendro and
  crc32c. Whatever still grows is therefore in something v6cc and v6main
  share and v6carry does not, or comes from timing rather than code. One run
  cannot tell these apart, and no heap profile was taken.
- The swings of up to 44 MB between samples look like the
  allocator returning freed memory and taking it again. This is not shown.
  With swings that size, a 65-minute least-squares slope has an uncertainty
  of several MB/h per process.
- Churn was comparable to the earlier control (596,000 against about
  590,000 label sets an hour in the two metrics), so the 0.15.3 processes
  saw as many new series as the 0.15.1 ones.
- The rise in every 15-minute process over the last 5 minutes is not
  explained. The dumps start at 5100 s, after the last sample.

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
