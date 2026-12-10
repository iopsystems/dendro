# Crash replay harness

The harness for
[2026-12-09-crash-replay.md](../2026-12-09-crash-replay.md). It is not part
of the crate or its workspace, and CI does not build it.

## Running it

From a dendro checkout whose HEAD holds this directory:

```sh
docs/journal/2026-12-09-crash-replay/submit.sh <commit> [label]
```

`<commit>` is any commit the checkout has (`origin/main`, a branch, a sha).
The script packs `git archive <commit>` with this directory, as committed
at HEAD, copied in at the same path, uploads it to SystemsLab
(https://iop-aws.systemslab.iop.systems), and submits `crash-replay.toml`:
one job on ext4 and one on xfs, each on its own `ec2-c7i-xlarge` host. It
prints the experiment id. `CR_CONTEXT=<id>` adds the experiment to an
existing context; without it the script creates one described by
`context.md`. `CR_WORKLOADS`, `CR_TICKS` and `CR_SAMPLE` override the
spec's defaults (`control append evict rebase kill convert`, 300, `all`).

Each job's stdout has one `RESULT workload=<w> fs=<fs> points= pass= fail=
fsck_not_clean=` line per workload, a `POINT` line for every point that
failed, and `RESULT crit=host`, `crit=mount` and `crit=log` lines for the
kernel, the mkfs version, the mount options and the log's entry counts. The
artifact `out-<label>-<fs>.tgz` holds `run.log`, every point's line in
`points-<w>-<fs>.txt`, and each workload's side channel in
`side-<w>-<fs>.txt`. The job fails only when the harness did not finish.
A failing point does not fail the job.

`CR_PATCH=control-nosync.patch` applies that patch to the packed tree with
`git apply`. The patch makes the v6 writer's `Media::sync`
(`src/archive/v6/writer.rs`) return without syncing, so dendro skips every
`fdatasync` it would issue through its writer. It is the dendro-side
control: run it with `CR_WORKLOADS=append` and some points must fail.

## Files

- `replayprobe/`: the Rust binary. It depends on the dendro tree four levels
  up (`path = "../../../.."`, with `test-support` for
  `Writer::set_rebase_while_writing`), so it builds against whichever commit
  `submit.sh` packed. Subcommands: `workload`, `check`, `fingerprint`,
  `entries`, `replay`; the comment at the top of `src/main.rs` lists them.
- `run.sh <fs> <bin dir> <out dir> [workloads]`: the per-host driver, as
  root.
- `job.sh`: the job body. Installs the tools, builds xfstests' `replay-log`
  (cloned from git.kernel.org at the commit in the spec's `XFSTESTS`; only
  `src/log-writes/` is compiled), `replayprobe`, and, for `convert`,
  `tools/old-format-helper` (dendro 0.8.3), then runs `run.sh`.
- `crash-replay.toml`: the SystemsLab spec.
- `submit.sh`: the one command above.
- `context.md`: the SystemsLab context's description (question, prediction,
  refutation).

## What one workload does

1. Three fresh 1 GiB loop devices (data, replay, snapshot exception store)
   and a 16 GiB one for the log, all on files in `/var/tmp` (the root EBS
   volume; `/tmp` is a tmpfs on these hosts).
2. `dmsetup create crlog` with the `log-writes` target over the data and
   log devices, `mkfs` with default options through it, the mark `mkfs`,
   and `mount` with default options.
3. For `convert` only: dendro 0.8.3 writes the v5 input (4 streams, 320
   ticks, sealed every 50) and its reference fingerprint is read from a copy
   off the recorded device.
4. `sync -f`, the mark `start`, then the workload, whose marks are sent
   after the call they name returns (`src/main.rs`, top comment). Its
   stdout, the side channel, goes to a file off the recorded device.
   dm-log-writes logs plain writes in completion order, each when the first
   flush sent after it completes; a FUA write when it completes; a mark when
   it is sent. So every write that a flush covered before a call returned is
   logged before that call's mark. A plain write that no flush has covered
   yet is logged after any mark sent before the next flush.
5. `umount`, the mark `unmounted`, `dmsetup remove crlog`.
6. `replayprobe replay`: replays the log onto the replay device in log
   order, stopping at each point (every flush or FUA entry after `start`, every
   other entry with `CR_SAMPLE=all`, else that many sampled with a fixed
   seed, and the last entry). At each, a non-persistent dm snapshot of the
   replay device is mounted with default options, so ext4's journal and
   xfs's log are recovered as after a power cut, and `replayprobe check`
   runs in a child process with the marks logged before the point. Then the
   snapshot is unmounted, `e2fsck -fn` or `xfs_repair -n` runs on it, and it
   is removed.

## The check at a point

With the marks before the point (`A<ts>` acknowledged ticks, `e<cutoff>`
evictions called, `E<cutoff>` evictions that returned, `F`/`J` a finalize and join that returned, `C` a
conversion that returned, `N` the archive created):

1. No file at the path passes only before `N` (and never for `convert`).
2. `Archive::open`, `verify(Quick)`, every row of the source read.
3. `ArchiveMut::open` and drop (the recovery a writer's open runs).
4. `Archive::open`, `verify(Full)`, every row read again.

The rows, at steps 2 and 4: every acknowledged tick at or above the highest
called eviction cutoff is present in all four streams; each stream reads
in strictly increasing order with no holes; the streams hold the same
ticks; every row's bytes are the ones written; the newest tick is at most
one past the last acknowledged one (six for `kill`, whose first process
queues five ticks without a sync before it dies); after `F` the source is
`complete`; step 4 holds no fewer rows than step 2. For `convert`, both
steps' fingerprint (every segment's bytes and every live row) equals the
v5 input's, and after `C` the file was already v6 before step 3.

## Workloads

| Name | What it does |
|---|---|
| `control` | `append` with each tick's mark written before it is durable: the mark, then 4 KiB appended and fsynced to another file in the directory, then `wal` and `sync`. The side file's write and flush put entries between the mark and the tick's write, so some points must fail. A mark written after `wal` races the writer thread, which commits the tick as soon as it receives it |
| `append` | create, `CR_TICKS` ticks with a `sync` after each, finalize, join |
| `evict` | as `append`, sealing every 40 ticks; every 100 ticks `evict_before(ts - 50)` and a `sync` (Index records and punches) |
| `rebase` | as `evict` with cutoff `ts - 30`, after `set_rebase_while_writing` lowers the thresholds (1 MiB, factor 2, retry 200 ms), so the rebase while writing runs; then the default thresholds back, 100 more ticks sealed every 20, and an eviction of all but the last 10, so the punched bytes pass a quarter of the file and the close rebases. The side channel's `FILE` lines (inode and birth time) show each rename onto the path |
| `kill` | process 1: create, `CR_TICKS` ticks with a sync each, five more queued without one, 20 ms, `SIGKILL`; the mark `K`; process 2: `Writer::open` (mark `O`), `resume_source`, `CR_TICKS` ticks after the last one it holds, finalize, join |
| `convert` | `ArchiveMut::open` of the v5 file in place, and drop (mark `C`) |

## Limits

- A replay point is a prefix of the block log, cut between whole bios. The
  crash states it reaches, and the ones it does not, are listed under
  Limits in the journal entry.
- One kernel (Debian 13's 6.12 cloud kernel on the AMI the tag runs), one
  host class, default mkfs and mount options.
- The loop devices are buffered (no `--direct-io`); the log records the
  bios the filesystem issued above them, which is what is replayed.
