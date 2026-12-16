# What ran the hindsight hosts out of memory

The rerun's two c7i.xlarge hosts ran out of memory about 3 h into an 11 h
run. Shmem grew about 0.92 GB/h. This note names the writer and gives the
harness change that stops the growth. All runs are on the iop-aws SystemsLab
instance, context 01a2808f-5c9e-70ea-e595-c76375ad8908. Each is one
c7i.xlarge with PLAN "4h:ext4 15m:xfs", set 1, the rerun's binaries and
`memprobe.sh` sampling every 60 s.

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
recording) stops the host's service and runs a second rezolus-v6main on 4241
for the recorder, configured as:

```toml
[defaults]
cgroup_attribution = false

[samplers.cpu_perf]
enabled = false
```

The harness's own agent, which every hindsight process reads, keeps
`task_attribution = true` on 4251.

| at | Shmem | MemAvailable | AnonPages | hindsight VmRSS, 10 summed |
| --- | --- | --- | --- | --- |
| 300 s | 440 MB | 4.40 GB | 1.78 GB | 1.34 GB |
| 3300 s | 486 MB | 3.50 GB | 2.57 GB | 2.08 GB |

Shmem now grows about 55 MB/h, against about 1.0 GB/h in the control. The
uploaded recording is 50,274,304 B for 3393 s. MemAvailable still falls
about 0.9 GB/h. Of that, 0.74 GB is the hindsight processes' own RSS
growth, which follows the same course as in the control (1.42 GB at 300 s
and 1.72 GB at 1200 s there, against 1.34 GB and 1.66 GB here). The run
finished with status 0, and all ten dumps were written.

About 0.43 GB of /tmp is in use before anything runs. It is the unpacked
binaries in /tmp/job/bin (about 310 MB) and the runner's downloaded copy of
the binaries tarball (94 MB).

## Inferred, not measured

- The memory left over 11 h. Without the recorder's growth, the remaining
  decline is the hindsight buffers' RSS. The 15-minute arms' RSS should
  level off once their window is full, and the 4-hour arms' RSS at 4 h. No
  run here went past 1 h, so whether an 11 h run fits in 8 GB is not shown.
- In the rerun's set 2, the agent's log ends at the starvation burst, and
  no hindsight stream reconnected afterwards. The agent probably hung or
  was killed. Nothing here shows which.

## For the next long run

- Pass `-p AGENT_PORT=4251` (run.toml's default now) for any run longer than
  about 2 h. `AGENT_PORT=4241` reproduces the old setup and its growth.
- The recorder's series now leave out per-cgroup and per-task detail. The
  host's memory, CPU, disk and network totals are all still there.
- The second agent adds its own BPF and sampling cost to the host. It does
  not use cpu_perf, so it does not compete for PMU counters.
