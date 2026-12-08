# Crash and fault probe

The probe for
[2026-12-02-fixed-v5-reject-arm.md](../../2026-12-02-fixed-v5-reject-arm.md),
section 2, and the harness for Gate 1 of
[2026-11-18-single-file-log-container.md](../../2026-11-18-single-file-log-container.md)
("Acceptance gates"). It is not part of the crate or its workspace, and CI
does not build it. It depends on the dendro checkout it sits in
(`path = "../../../.."`) with the `test-support` feature. It uses dendro's
public API (`Writer`, `Archive`, `ArchiveMut`, `read`, `archive::sniff`,
`rewrite::copy_forward`, `segment`'s `SegmentEncoder` and its types, `keys`)
and three `test-support` items (`Writer::single`, `Writer::finalize_single`,
`Writer::commits_for_test`). It builds against v6 (at `main`), and uses
v6-only API (`SourceWriter::dropped_ticks`, `Archive::read_snapshot`), so it
no longer builds against v5. Gate 1's v5 arm runs the probe as it was at
3dc5c1b, built against dendro 3dc5c1b (v5), with that commit's `run.sh`
(`gate1-v5-spec.toml`).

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
rename or link target (`to=<suffix>`). A write's detail is
`head=<hex>`, its first 24 bytes, from which the driver reads a v6 record's
kind (byte 4) and its `index_offset` (bytes 16 to 23); a record is one
`pwrite`. The action is `KILL`, `EIO`, or `SHORT=<bytes written>`, so the log
says which mode fired. `faultshim_count()` is the count so far and
`faultshim_thread_count()` the count of calls made on the calling thread.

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
crashprobe view <path> <secs>
crashprobe copies <dir>
crashprobe fulldisk <APFS|HFS+>          (macOS)
```

`child`, `refused-open-peer` and `convert-setup` are run by `sweep`, and
`copies-reader` by `copies`. Three commands test Gate 1 rows without the
shim, so they run on macOS and Linux:

- `view` (row F2 (b)): a reader holds one view of a finished archive, inside
  one `read_snapshot` entered before the writer starts, while another
  process (`twouser-resume`) resumes it and writes for `<secs>` with seals,
  retention every 250 ticks and any rebase. Every read must be the view's
  first answer or `Error::Evicted`, and one must be `Evicted`. Prints
  `VIEW ok=...`.
- `copies` (row F3): a `snapshot_into` copy of a live archive, a
  `serialize` image written to a file, an in-place conversion's file and a
  `copy_forward` copy. A `Writer` resumes each and appends 50 ticks while a
  reader process, opened before it, refreshes until it has read every tick.
  The v5 input comes from `CRASHPROBE_V5_BIN` (below). Prints one `COPY`
  line per kind and `COPIES ok=...`.
- `fulldisk` (row F5 on macOS): attaches a 64 MiB RAM disk, writes 50 ticks,
  fills the volume until `ENOSPC`, then appends ticks with a `sync` after
  each, and a `clock_offset` commit after each failed tick, until the writer
  refuses them. It passes when no tick acknowledged by `sync` is missing,
  `dropped_ticks` equals the accepted ticks not in the file, and the writer
  stopped after 30 dropped ticks counted from the last tick that committed.
  Prints `FULLDISK ok=...`. The
`twouser-*` commands are the two-account case (`run.sh twouser`). Each
reader prints `READER ... sound= evicted= unsound=`: a pass whose only
errors were `Error::Evicted` after three refreshes counts as `evicted`, and a
pass with `Error::Corrupt` or a wrong row as unsound.

`sweep` runs the trace (the shim armed, never acting), checks it, then one
child per fault point. Points are the comma list given, or else Gate 1's
rule: calls 1 to 20 of the trace, 60 more spread over the rest, every sync,
truncate (`fallocate` included) and `name` call with the call before and
after it, and a control point after the last call, at which the child runs
to the end and is then killed. A scenario marked "every" below takes every
call of the trace and the control point instead. A trace of 80 calls or
fewer is always taken whole.

Environment for `sweep`: `CRASHPROBE_JOBS=N` runs N points at a time (the
`RUN` lines then come in completion order); `CRASHPROBE_PLAN=1` prints the
trace's `PLAN` line (calls, points, calls per operation) and stops;
`CRASHPROBE_V5_BIN` names a probe built against a v5 dendro, which
`convert` and `copies` run as `convert-setup` to make their v5 input;
`CRASHPROBE_RUNS` and `CRASHPROBE_SEED` set `random`'s run count and seed.

The check after each child: a read-only `Archive::open` and
`verify(Quick)`; the recovery open (`ArchiveMut::open` and drop); every row
of every stream of the source labelled `crash` read back and compared with
the ticks the child acknowledged (a tick is acknowledged when `sync`
returned `Ok` after it was queued); live rows the file holds that a segment
covers, counted over every source (a half-applied seal); `verify(Full)`; and
a new `Writer` that opens, adds a source, appends and joins, whose tick must
then read back (a writer that appended after a torn tail without truncating
it would leave its record where no read reaches). A read that
returns `Error::Evicted` is retried after `Archive::refresh`, up to three
times (`evicted_retries=` counts them); `Error::Corrupt` from any read is a
failure (`corrupt=`). A point passes when no acknowledged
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

`checkpoint` and `vacuum` count `write,sync,trunc` only, as at fd5f378, and
`ioerr` counts `sync` by default; every other scenario counts all four
classes. The `targeted` call numbers in `run.sh` are fd5f378's, for the v5
runs; Gate 1's fault-point rule takes their place on v6. `FAULT_OPS`, `FAULT_FILES`
and `FAULT_MODE` in the environment override a scenario's defaults.

| Scenario | Row | What the child does (the armed window in bold) | Points | Scenario check |
|---|---|---|---|---|
| `create` | F10 | **create** (written under `<path>.dendro-create-<hex>`, renamed, the directory synced), then **5 ticks**; counting from process start | default | the common check, and whether `create` of the path then succeeds (`recreate=`) |
| `seal` | L1 | 600 ticks of four streams, then **one seal of all four and its sync, 20 ticks and the join**; the join's `Index` lets v6 punch the tick records the seal retired, so the window holds the punch | default | common |
| `checkpoint` | (v5 only) | **3,000 ticks, a seal every 500**, counting writes to the archive file only (`FAULT_FILES=main`), which in WAL mode only a checkpoint makes | default | common |
| `vacuum` | (v5 only) | 1,000 ticks sealed every 100, then **`evict_before(901)` and its sync**, then 20 ticks | default | common, for ticks from 901 |
| `ioerr` | L5, L6 | 100 ticks, then **200 ticks**, then a `sync`, the writer's `dropped_ticks` (`D dropped=`) and a clean join; `EIO` from the Nth sync by default | default | common, and `ioerr=[...]`: `dropped_ticks` equals the ticks `wal` accepted that are not in the file, and once 30 or more were dropped some call reported the consecutive-failure error; the join's result is in the `child=` lines |
| `refused-open` | F1 | 99 ticks; then, **armed**, tick 100 (the control), a thread of the same process opens and closes the archive with `std::fs::File`, `sniff` and `Archive::open`, then `ArchiveMut::open` and `Writer::open` from this process and from a second process (`refused-open-peer`); then 100 ticks | the trace only: no fault points unless given | every `R` line: the thread's opens succeed, the four writing opens are refused with `Error::InUse`, tick 100 was counted (`control_calls` above 0; this needs the default `FAULT_FILES` and `FAULT_OPS`, since on v5 the tick writes only the `-wal`), and the opens made no counted call (`counted_calls 0`), from the second process and from this one. This process's count is taken after the writer has been idle for 500 ms (the sync marker after tick 100 written), and an `I` line reports `thread_calls`, the calls counted on the threads that ran the opens, which tells a heartbeat or idle sync inside the window from a call the opens made. `n/a` is accepted only when the shim path given does not exist; a shim that exists and did not load fails. A child that reached `DONE` without its `R` lines fails; then the common check, which finds any acknowledged tick a refused open lost |
| `addresume` | F8 | a source with 50 ticks is finalized; then **`add_source` of a second source (`added`), and `resume_source` of the first**, each followed by a `sync`; then 10 ticks on the resumed source. Uses an encoder with a version, so `add_source` records `encoder` | every | `added=[absent]` or `[complete]` (one `writer_sessions` entry, `encoder`, a heartbeat interval and a beat); `resumed=[not-resumed]` (`complete` set, one session, heartbeat at the `FINALIZED beat=` value the child printed before the resume) or `[resumed]` (`complete` clear, two sessions, heartbeat above that value); anything else is `TORN(...)`. When the child could not read the beat, the state carries `beat_before=none` and the beat is not judged. The last `PHASE` line in `child=` says which call the kill hit |
| `tick2` | F13 | two sources (`crash`, `crash2`); 10 ticks, then **50 two-source ticks through `Writer::wal_tick`**, each acknowledged by a `sync`; then, unarmed, a tick at ts 61 naming `crash` and a source id the archive does not hold | every | `tick2=[...]`: every tick 1 to 60 has rows in all four streams of both sources or of neither (`torn_ticks=0`), and every acknowledged tick is in `crash2` too. `unknown_source=[...]`, judged when the child reached it: no row of the tick was written for `crash` (a failed read reports `read-error`, a failure), an error from `wal_tick` or the next `sync` names the unknown id, and on v6 the file's size did not change and its last record (found from the file's tail) is the same record, byte for byte. A child that reached `DONE` without its `U` line fails |
| `index` | L2 | **3,000 ticks, a seal every 500**, every file counted | default | common. In `short` mode, `SUMMARY` counts `torn_final_index=`, the points whose torn final write is an `Index` record (from the write's `head=`), and reports `requirement=[FAILED ...]` when there is none. v6 only |
| `punch` | L3 | 1,000 ticks sealed every 100, then **`evict_before(901)`, its sync and 20 ticks**, so the window holds the `Index` after the eviction and the punches after it | default | common, for ticks from 901. From each point's log, `punch=[...]`: the eviction commit is the first `Commit` written in the window that is longer than a 64-byte sync marker, and its `index_offset` is the last `Index` before it; the punches that ran on the archive before any rename onto it are counted, and those whose range ends past the start of that `Index` (a punch may start below it and run past it: on xfs the last punch of the eviction covered 8,671,232..14,970,880 across an `Index` at 9,447,384). `SUMMARY` reports `requirement=[FAILED ...]` unless some point has one. v6 only |
| `rebase` | L4 | 1,000 ticks sealed every 100, `evict_before(801)` (eight of ten segments dead), finalize, then **the join**, at which v6 rebases | every | common, for ticks from 801, and after the next writer nothing is left beside the archive whose name starts with its name (a stale `<path>.dendro-rebase`). v6 only |
| `random` | C2 | **3,000 ticks, sealing every 250**; each of `CRASHPROBE_RUNS` children (default 100) is killed after a random delay up to the trace's duration and, with the shim, at a random call of the trace; the seed is printed (`RANDOM seed=`) | the runs | common |
| `convert` | C1 (k) | **`ArchiveMut::open`** of a copy of a finished v5 archive (450 ticks, sealed every 100), then drop. `sweep` makes the v5 input once by running `convert-setup` with `DENDRO_FORMAT=5`, as `CRASHPROBE_V5_BIN` when that is set | every | common, against the input's 450 ticks, and nothing left beside the archive (a `.dendro-convert-*` file). v6 only |

`sweep` refuses `index`, `punch`, `rebase` and `convert` (exit status 3,
with a message) unless an archive the build creates sniffs as
`Stamped { version: 6 }`. On the measurement branch, set `DENDRO_FORMAT=6`
if its default is 5; the children inherit the environment. `convert` also
refuses if its `convert-setup` does not make a v5 file.

The `rebase` scenario rebases at the join of a finished archive. Since the
background `Writer` also rebases while writing (FORMAT-v6 §10.6), any
scenario's file may be replaced at its path inside the window; the shim
matches by path, so it counts the calls on `<path>.dendro-rebase` and on the
replaced file (logged as `<path> (deleted)`) as well. The checks read the
path, so they read whichever file is there. Row L3's judgement stops at the
first rename onto the archive (`rebased=` in `punch=[...]`), since offsets
after it are in another file.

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
target/release/crashprobe sweep seal /mnt/t/seal ./faultshim.so              # Gate 1's points
target/release/crashprobe sweep punch /mnt/t/punch ./faultshim.so 26,27,28   # given points
FAULT_MODE=short CRASHPROBE_JOBS=4 target/release/crashprobe sweep index /mnt/t/short ./faultshim.so
CRASHPROBE_V5_BIN=<v5 probe> target/release/crashprobe sweep convert /mnt/t/cv ./faultshim.so
```

On macOS, without the shim (which is Linux only), `refused-open`,
`addresume`, `tick2`, `seal`, `index`, `punch`, `rebase`, `convert` and
`random` run as `target/release/crashprobe sweep <scenario> <dir>
/nonexistent.so`: with no counted calls there is one point, the control (for
`random`, the runs), and the scenario checks run on it (for `refused-open`,
the trace run, which is its test). `view`, `copies` and `fulldisk` need no
shim.

`run.sh <ext4|xfs> <group> <outdir>` makes a fresh filesystem on a loop
device and runs one group; `gate1-spec.toml` is the SystemsLab spec that
runs it for v6 from an uploaded source tarball (it also builds the v5 probe
at 3dc5c1b for `$V5BIN` and the old-format helper for `$HELPER`), and
`gate1-v5-spec.toml` runs the v5 arm. The v6 groups:

| Group | Runs |
|---|---|
| `plan` | `shimtest`, and each scenario's `PLAN` line in both kill modes |
| `sweep` | the scenario `$SCEN` in each mode of `$MODES` (default `kill short`), four points at a time; fails on any failed point or `FAILED` requirement |
| `ioerr6` | rows L5 and L6: `EIO` once from the Nth sync (1, 2, 3, 10) and write (1, 5, 50), `EIO` then `SIGKILL`, and `EIO` from every sync |
| `refused6` | row F1, five times |
| `twouser6` | row L7, cases A to D (D needs `$HELPER`) |
| `cargo` | clippy and the library's tests, ignored ones included, with the temporary directory on the filesystem under test, as root and (for finding 2's case (d)) as an unprivileged user |
| `romount` | `tests/read_only_mount.rs` alone, as root (finding 2's cases (e) and (f)) |
| `procs` | `view` and `copies` (rows F2 (b) and F3, the other party in another process), no shim |
| `ctest` | one library test, `$CTEST`, six times with the temporary directory on the filesystem under test |

`mutations/` holds one patch per Gate 1 mutation, named for its row
(`F2e-1.patch`; a row with several mutations has several). The spec's `MUT`
parameter applies one to the source before building, runs the group, and
inverts the verdict: the experiment succeeds, with `MUTATION <name> RED` in
its log, when the group failed. Read the log to confirm that the row's own
check is what failed. Rows whose test is a library test run their patch
under `cargo test` on macOS instead.

The v5 groups (`kill`, `targeted`, `create`, `ioerr`, `gate1`, `twouser`)
are the fixed-v5 entry's; their `targeted` call numbers come from the
traces of the `kill` group at fd5f378. `drop-wal` and `cover` are v5
mutations of the check.
