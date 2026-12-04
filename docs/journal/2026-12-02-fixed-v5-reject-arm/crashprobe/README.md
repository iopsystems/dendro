# Crash and fault probe

The probe for
[2026-12-02-fixed-v5-reject-arm.md](../../2026-12-02-fixed-v5-reject-arm.md),
section 2, and the harness for Gate 1 of
[2026-11-18-single-file-log-container.md](../../2026-11-18-single-file-log-container.md)
("Acceptance gates"). It is not part of the crate or its workspace, and CI
does not build it. It depends on the dendro checkout it sits in
(`path = "../../../.."`) with the `test-support` feature. It uses dendro's
public API (`Writer`, `Archive`, `ArchiveMut`, `read`, `archive::sniff`,
`segment`'s `SegmentEncoder` and its types, `keys`) and three
`test-support` items (`Writer::single`, `Writer::finalize_single`,
`Writer::commits_for_test`), and builds against v5 (at `main`). It
is written to build against v6 too (error variants matched by name,
`refresh` found by method lookup); that has not been tried.

Two parts:

- `faultshim.c`, an `LD_PRELOAD` library (Linux only). It counts calls on
  the archive's files and, at the Nth one, sends the process `SIGKILL` or
  fails the call with `EIO`. The environment variables are listed at the
  top of the file.
- `crashprobe`, the driver. `sweep` runs one child with the shim counting
  but never acting (the trace), then one child per fault point. After each
  child dies it checks the archive (below).

## The shim

Four classes of call, chosen with `FAULT_OPS` (a comma list; all four by
default when the variable is unset):

| Class | Calls |
|---|---|
| `write` | `write`, `pwrite`, `writev`, `pwritev` on a descriptor whose path starts with `FAULT_PREFIX` |
| `sync` | `fsync`, `fdatasync` of such a descriptor |
| `trunc` | `ftruncate`, `fallocate` of such a descriptor |
| `name` | `rename`, `renameat`, `renameat2`, `link`, `linkat`, `unlink`, `unlinkat` where either path starts with `FAULT_PREFIX` (the archive, its sidecars and temporary names such as `<path>.dendro-rebase`), and `fsync` or `fdatasync` of the directory that holds the archive |

A path given to a `name` call is made absolute against the current
directory or the `*at` call's directory descriptor before it is matched.
With `FAULT_FILES=main`, every class counts only calls on the archive file
itself, and the directory `fsync` is not counted. Calls made through a raw
`syscall(2)` are not seen.

Fault modes, chosen with `FAULT_MODE`:

| Mode | At call N |
|---|---|
| `kill` (default) | `SIGKILL` before the call runs; never leaves a partial write |
| `short` | at a `write` call, runs the write with half its length (half the bytes of the whole vector for `writev` and `pwritev`), then `SIGKILL`; at a `sync`, `trunc` or `name` call, the same as `kill`. The shim's lock is held from the count to the kill, so no other thread's call is counted or logged in between; a call another thread counted earlier can still run in that window |
| `eio` | fails call N with `EIO`, without running it |
| `eio-from` | fails call N and every counted call after it |
| `eio-kill` | fails call N with `EIO`, `SIGKILL` at call N+1 |

`FAULT_LOG` gets one line per counted call:
`<count> <op> <file> off=<offset> len=<bytes> [detail] [action]`. `<file>` is
the path's suffix after `FAULT_PREFIX` (`(main)` for the archive itself,
`-wal`, `.dendro-rebase`), or `(dir)` for the directory. The detail is the
`fallocate` mode (`mode=0x3(PUNCH_HOLE|KEEP_SIZE)` is a punch;
`mode=0x0(PREALLOCATE)` and `mode=0x1(KEEP_SIZE)` are preallocations) or a
rename or link target (`to=<suffix>`). The action is `KILL`, `EIO`, or
`SHORT=<bytes written>`, so the log says which mode fired.

`crashprobe shimtest <dir> <shim>` checks the shim on the host: a child
makes each call through std and libc (a `pwrite`, a preallocation, a punch,
`fdatasync`, `ftruncate`, `fsync`, a rename of a `.dendro-rebase` name, a
hard link and its removal, and an `fsync` of the directory), and the log
must hold a line for each; then a child in `short` mode at its first
`pwrite` of 1,000 bytes must die by `SIGKILL` with a 500-byte file and a
`SHORT=500` line. It prints the logs and `SHIMTEST ok=true` or `ok=false`.
Against v5, the self-test is where `fallocate`, rename and link lines are
seen.

## The driver

Subcommands:

```
crashprobe sweep <scenario> <dir> <shim> [points]
crashprobe shimtest <dir> <shim>
crashprobe twouser-create|twouser-resume|twouser-read|twouser-reopen ...
```

`child`, `refused-open-peer` and `convert-setup` are run by `sweep`. The
`twouser-*` commands are the two-account case (`run.sh twouser`). Each
reader prints `READER ... sound= evicted= unsound=`: a pass whose only
errors were `Error::Evicted` after three refreshes counts as `evicted`, and a
pass with `Error::Corrupt` or a wrong row as unsound.

`sweep` runs the trace (the shim armed, never acting), checks it, then one
child per fault point. Points are the comma list given, or else calls 1 to
20 of the trace, 60 more spread over the rest, and a control point after
the last call, at which the child runs to the end and is then killed. A
scenario marked "every" below takes every call of the trace and the control
point instead. A trace of 80 calls or fewer is always taken whole.

The check after each child: a read-only `Archive::open` and
`verify(Quick)`; the recovery open (`ArchiveMut::open` and drop); every row
of every stream of the source labelled `crash` read back and compared with
the ticks the child acknowledged (a tick is acknowledged when `sync`
returned `Ok` after it was queued); live rows the file holds that a segment
covers, counted over every source (a half-applied seal); `verify(Full)`; and
a new `Writer` that opens, adds a source, appends and joins. A read that
returns `Error::Evicted` is retried after `Archive::refresh`, up to three
times (`evicted_retries=` counts them); `Error::Corrupt` from any read is a
failure (`corrupt=`). The probe matches these by the variant's name, and
calls `refresh` only where the build's `Archive` has one, so it still
compiles against v5, which has neither. A point passes when no acknowledged
tick is missing, no row is duplicated or wrong, every check is clean, the
next writer works, and the scenario's own check (below) passes.

Each `RUN` line names the mode, the call the fault hit (`fault=[...]`, the
shim's log line) and, for a `short` point, `torn_final_write=[...]`: `yes`
when the half write wrote at least one byte, the file it hit ends exactly
where it ended, and the full write would have gone further, so the file
ends in a torn write; `no` otherwise. It is read before anything reopens
the file. `SUMMARY` counts the `yes` points as `torn_final_writes=`.

Exit status 2: the shim exists but the trace counted no calls (a path the
shim cannot match), or an unknown scenario. `refused-open` run without
points is exempt: its own check then fails with
`same-process control_calls 0` (or `n/a` if the shim did not load).
An empty trace with `control_calls` above 0 also exits 2: the shim
loaded but wrote nothing to `FAULT_LOG`. Exit status 3: a v6-only
scenario on a build that does not create v6.

### Scenarios

The fixed-v5 entry's scenarios count `write,sync,trunc` only, as at
fd5f378, so the `targeted` call numbers in `run.sh` still apply to them on
v5. The Gate 1 scenarios count all four classes. `FAULT_OPS`, `FAULT_FILES`
and `FAULT_MODE` in the environment override a scenario's defaults.

| Scenario | Row | What the child does (the armed window in bold) | Points | Scenario check |
|---|---|---|---|---|
| `create` | F10 | **create**, then **5 ticks**; counting from process start | default | the common check, and whether `create` of the path then succeeds (`recreate=`) |
| `seal` | L1 | 600 ticks of four streams, then **one seal of all four and its sync**, then 20 ticks | default | common |
| `checkpoint` | (v5 only) | **3,000 ticks, a seal every 500**, counting writes to the archive file only (`FAULT_FILES=main`), which in WAL mode only a checkpoint makes | default | common |
| `vacuum` | (v5 only) | 1,000 ticks sealed every 100, then **`evict_before(901)` and its sync**, then 20 ticks | default | common, for ticks from 901 |
| `ioerr` | L5, L6 | 100 ticks, then **200 ticks**, then a clean join; `EIO` from the Nth sync by default | default | common; the join's result is in the `child=` lines |
| `refused-open` | F1 | 99 ticks; then, **armed**, tick 100 (the control), a thread of the same process opens and closes the archive with `std::fs::File`, `sniff` and `Archive::open`, then `ArchiveMut::open` and `Writer::open` from this process and from a second process (`refused-open-peer`); then 100 ticks | the trace only: no fault points unless given | every `R` line: the thread's opens succeed, the four writing opens are refused with `Error::InUse`, tick 100 was counted (`control_calls` above 0; this needs the default `FAULT_FILES` and `FAULT_OPS`, since on v5 the tick writes only the `-wal`), and the second process's opens made no counted call (`counted_calls 0`). `n/a` is accepted only when the shim path given does not exist; a shim that exists and did not load fails. A child that reached `DONE` without its `R` lines fails; then the common check, which finds any acknowledged tick a refused open lost. This process's `counted_calls` is reported, not judged: the writer thread may write a heartbeat meanwhile |
| `addresume` | F8 | a source with 50 ticks is finalized; then **`add_source` of a second source (`added`), and `resume_source` of the first**, each followed by a `sync`; then 10 ticks on the resumed source. Uses an encoder with a version, so `add_source` records `encoder` | every | `added=[absent]` or `[complete]` (one `writer_sessions` entry, `encoder`, a heartbeat interval and a beat); `resumed=[not-resumed]` (`complete` set, one session, heartbeat at the `FINALIZED beat=` value the child printed before the resume) or `[resumed]` (`complete` clear, two sessions, heartbeat above that value); anything else is `TORN(...)`. When the child could not read the beat, the state carries `beat_before=none` and the beat is not judged. The last `PHASE` line in `child=` says which call the kill hit |
| `tick2` | F13 | two sources (`crash`, `crash2`); 10 ticks, then **50 two-source ticks through `Writer::wal_tick`**, each acknowledged by a `sync`; then, unarmed, a tick at ts 61 naming `crash` and a source id the archive does not hold | every | `tick2=[...]`: every tick 1 to 60 has rows in all four streams of both sources or of neither (`torn_ticks=0`), and every acknowledged tick is in `crash2` too. `unknown_source=[...]`, judged when the child reached it: no row of the tick was written for `crash` (a failed read reports `read-error`, a failure), an error from `wal_tick` or the next `sync` names the unknown id, and on v6 the file's size did not change. A child that reached `DONE` without its `U` line fails |
| `index` | L2 | **3,000 ticks, a seal every 500**, every file counted | default | common. v6 only |
| `punch` | L3 | 1,000 ticks sealed every 100, then **`evict_before(901)`, its sync and 20 ticks**, so the window holds the `Index` after the eviction and the punches after it | default | common, for ticks from 901. v6 only |
| `rebase` | L4 | 1,000 ticks sealed every 100, `evict_before(801)` (eight of ten segments dead), finalize, then **the join**, at which v6 rebases | every | common, and after the next writer nothing is left beside the archive whose name starts with its name (a stale `<path>.dendro-rebase`). v6 only |
| `convert` | C1 (k) | **`ArchiveMut::open`** of a copy of a finished v5 archive (450 ticks, sealed every 100), then drop. `sweep` makes the v5 input once by running `convert-setup` with `DENDRO_FORMAT=5` | every | common, against the input's 450 ticks, and nothing left beside the archive (a `.dendro-convert-*` file). v6 only |

`sweep` refuses `index`, `punch`, `rebase` and `convert` (exit status 3,
with a message) unless an archive the build creates sniffs as
`Stamped { version: 6 }`. On the measurement branch, set `DENDRO_FORMAT=6`
if its default is 5; the children inherit the environment. `convert` also
refuses if `DENDRO_FORMAT=5` does not make a v5 file. Not yet in the
driver: row L2's requirement that a `short` point leave a torn final
`Index` record (the driver reports `torn_final_write`, but cannot tell an
`Index` from another record), and row L3's requirement that a punched range
lie after the last `Index` written before the eviction commit (the shim
logs the punch ranges; the `Index` offsets need v6's API); row F13's
"last record unchanged" for the unknown-source tick (the driver compares
the file's size only); row F1's requirement that the refusing opens make no
counted call, for the opens from the writer's process (their
`counted_calls` is reported, not judged, since the writer thread may write
a heartbeat meanwhile; only the second process's count is judged); and the
Gate 1 rule that every sync, truncate, `fallocate` and `name` call be a
fault point with the call before and after it (`sweep` takes calls 1 to 20,
60 spread over the rest, and the control, except in scenarios that run every
call).

### Mutations: the check can fail

`CRASHPROBE_MUTATE` makes a run the check must fail:

| Value | Effect | Must report |
|---|---|---|
| `drop-wal` | deletes the `-wal` after each kill | missing rows; on `seal` at a control point, `missing=80 ok=false` |
| `cover` | inserts a segment over `s0`'s newest 10 live rows without deleting them (a half-applied seal) | covered WAL rows |
| `tick2-split` | in `tick2`, each source's rows go in their own commit (what v5's per-source fallback does), and tick 60's `crash2` half is never sent | `torn_ticks=1` at the control point; on Linux, torn ticks at the points between the two commits |

## Build and run

On Linux, as root for the loop device and the two users:

```sh
cargo build --release
cc -O2 -shared -fPIC -o faultshim.so faultshim.c -ldl
target/release/crashprobe shimtest /mnt/t/shimtest ./faultshim.so
target/release/crashprobe sweep seal /mnt/t/seal ./faultshim.so            # automatic points
target/release/crashprobe sweep vacuum /mnt/t/vac ./faultshim.so 26,27,28  # given points
FAULT_MODE=short target/release/crashprobe sweep seal /mnt/t/short ./faultshim.so
target/release/crashprobe sweep addresume /mnt/t/ar ./faultshim.so
CRASHPROBE_MUTATE=drop-wal target/release/crashprobe sweep seal /mnt/t/m ./faultshim.so 1000000
```

The last command is the check's negative control: it deletes the `-wal`
after the kill and must report missing rows.
On macOS, without the shim (which is Linux only), the same control runs as
`CRASHPROBE_MUTATE=drop-wal target/release/crashprobe sweep seal <dir> /nonexistent.so 1`
and must report `missing=80 ok=false`. `refused-open`, `addresume` and
`tick2` also run on macOS without the shim, as
`target/release/crashprobe sweep <scenario> <dir> /nonexistent.so`: with no
counted calls there is one point, the control, and the scenario checks run
on it (for `refused-open`, the trace run, which is its test).

`run.sh <ext4|xfs> <kill|targeted|create|ioerr|gate1|twouser> <outdir>`
makes a fresh filesystem on a loop device and runs one group; it is what
the SystemsLab jobs ran. `gate1` runs `shimtest`, `seal` in `short` mode
(failing unless every point passes and at least one left a torn final
write), `addresume`, `tick2`, `refused-open` and the `tick2-split`
mutation (failing unless it reports a torn tick). The `targeted` group's call numbers come from the traces of the
`kill` group at fd5f378 and must be recomputed for another commit or
another container. They also assume each child finishes within 5 s: the
writer's heartbeat (every 5 s) and passive checkpoint (every 10 s) add
writes that shift the count. Check the `fault=[...]` operation in each
`RUN` line.

Against v6: `checkpoint` and `vacuum` have no counterpart (`index` and
`punch` replace them), and the `targeted` call numbers do not carry over.
