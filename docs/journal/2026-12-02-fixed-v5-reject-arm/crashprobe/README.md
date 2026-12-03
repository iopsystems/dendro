# Crash and fault probe

The probe for
[2026-12-02-fixed-v5-reject-arm.md](../../2026-12-02-fixed-v5-reject-arm.md),
section 2. It is not part of the crate or its workspace, and CI does not
build it. It depends on the dendro checkout it sits in (`path = "../../../.."`)
with the `test-support` feature, and uses only dendro's public `Writer` and
`Archive` API, so it runs unchanged against any container behind that API.

Two parts:

- `faultshim.c`, an `LD_PRELOAD` library (Linux only). It counts `write`,
  `pwrite`, `writev`, `pwritev`, `fsync`, `fdatasync`, `ftruncate` and
  `fallocate` calls on descriptors whose path starts with the archive's path,
  and at the Nth one sends the process `SIGKILL` or fails the call with
  `EIO`. The environment variables are listed at the top of the file.
- `crashprobe`, the driver. `sweep` runs one child with the shim counting
  but never acting (the trace), then one child per fault point. After each
  child dies it checks the archive: a read-only open and `verify(Quick)`,
  the recovery open (`ArchiveMut::open` and drop), every row of every stream
  read back and compared with the ticks the child acknowledged (a tick is
  acknowledged when `sync` returned `Ok` after it was queued), `verify(Full)`,
  and a new `Writer` that opens, adds a source, appends and joins.

Build and run on Linux, as root for the loop device and the two users:

```sh
cargo build --release
cc -O2 -shared -fPIC -o faultshim.so faultshim.c -ldl
target/release/crashprobe sweep seal /mnt/t/seal ./faultshim.so            # automatic points
target/release/crashprobe sweep vacuum /mnt/t/vac ./faultshim.so 26,27,28  # given points
CRASHPROBE_MUTATE=drop-wal target/release/crashprobe sweep seal /mnt/t/m ./faultshim.so 1000000
```

The last command is the check's negative control: it deletes the `-wal`
after the kill and must report missing rows.
On macOS, without the shim (which is Linux only), the same control runs as
`CRASHPROBE_MUTATE=drop-wal target/release/crashprobe sweep seal <dir> /nonexistent.so 1`
and must report `missing=80 ok=false`.

`sweep` exits with status 2 if the shim exists but the trace counted no
calls, which is what a path the shim cannot match would produce.

`run.sh <ext4|xfs> <kill|targeted|create|ioerr|twouser> <outdir>` makes a
fresh filesystem on a loop device and runs one group; it is what the
SystemsLab jobs ran. The `targeted` group's call numbers come from the
traces of the `kill` group at fd5f378 and must be recomputed for another
commit or another container. They also assume each child finishes within 5 s: the writer's
heartbeat (every 5 s) and passive checkpoint (every 10 s) add writes that
shift the count. Check the `fault=[...]` operation in each `RUN` line.

Scenarios (`child` in `src/main.rs`): `create` (armed from process start),
`seal` (one seal of four 600-row streams, then its autocheckpoint),
`checkpoint` (3,000 ticks, counting writes to the archive file only, which
in WAL mode only a checkpoint makes), `vacuum` (a retention pass that evicts
36 of 40 segments, then the writer's reclaim with `incremental_vacuum`), and
`ioerr` (`EIO` after 100 ticks; `FAULT_MODE` and `FAULT_OPS` choose which
call fails and how).

Against v6: the `checkpoint` scenario has no counterpart (every v6 write is
to the archive file), and the `targeted` call numbers do not carry over.
Everything else runs as it is.
