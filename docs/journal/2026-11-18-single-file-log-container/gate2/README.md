# Gate 2 harness

The measurement harness for "Gate 2: performance and size" in
[../../2026-11-18-single-file-log-container.md](../../2026-11-18-single-file-log-container.md).
It is not part of the crate or its workspace, and CI does not build it.
Results are in that entry, section "Gate 2 results".

## The two arms

- v5: dendro at 3dc5c1b, whose `src/` is identical to 0.8.4-alpha.0 at
  fd5f378 (the reference the gate names), with `v5.patch`.
- v6: the tree this directory ships in, with `v6.patch`.

Both patches add a `dendro::gate2` module of measurement hooks: writer-loop
iteration times by kind (timer, tick, seal, other), the seal batch's commit
time, v6 punch time, timer syncs (v5 checkpoints, v6 `Durability::Full`
syncs), the last v6 open's counters (index length, records and bytes after
the index, restarts), and on macOS a switch for what a v6 commit's sync
calls (`F_BARRIERFSYNC` as shipped, `fsync`, or `F_FULLFSYNC`). The v5 patch
also writes the close line of `DENDRO_SPACE_STATS` (v6 has it already).
Nothing is recorded unless the bench sets `gate2::ON`.

`prepare.sh <this tree> <a git repository holding 3dc5c1b>` writes the two
patched trees to `bench/build/{v5,v6}`, and copies versioned 0.8.4 and
0.8.99 in `bench/build/{v5,v6}-rel` for rezolus's `[patch.crates-io]`.

## Binaries

- `bench/` (`gate2bench`) links both versions into one binary
  (`dendro5`, `dendro6`). An arm whose name starts with `v5` runs the v5
  crate; any other the v6 crate. `v6fsync` and `v6full` set the v6 commit
  sync on macOS. Subcommands: `tick` (W1, W2 on I1), `open` (R1), `opens`
  (R2), `scan` (R3), `fetch` (R4), `fingerprint`, `inplace` and
  `copyforward` (correctness check 1), `convert` (R5), `live` and `stat`
  (S1 to S3). Each prints `RESULT key=value` lines.
- `query/` (`gate2query`) is built inside a rezolus 34b1e426 checkout by
  `query-build.sh`, once per dendro version (`gate2query-v5`,
  `gate2query-v6`); with `G2_REZOLUS=1` it also builds `rezolus-v5` and
  `rezolus-v6`. Subcommands: `list`, `answers` (correctness check 2) and
  `run` (Q1, Q2).

## Running

- Linux: `gate2-build.toml` builds every binary on SystemsLab and uploads
  them; `gate2-run.toml` (and its `-i4`, `-i4-split` and `-i4src`
  variants) runs one mode of `linux-run.sh` (`i1`, `i1diag`, `i1sync`,
  `i2`, `i3`, `i4src`, `i4`, `s1`) on a fresh ext4 or xfs filesystem on a
  24 GiB loop device with `--direct-io=on`. `gate2-run-i4-split.toml`
  takes an input uploaded in two parts, `<INPUT>.aa` and `<INPUT>.ab`,
  for an input above the server's upload limit.
- macOS: `gate2bench tick --dir <apfs dir> --arms v5a,v5b,v5c,v6a,v6fsync,v6full`
  for I1, and `mac-run-i4.sh` for I4.
- `analyze.py <result files>` applies the gate's rule (reference, floor,
  T, verdict, placebo) to the `RESULT` lines, and reports R5, correctness
  checks 1 and 2 and S1 on I4.
- `analyze_live.py <run.log> [--i3]` checks W3, S1 on I2 and S2 on an
  `i2` run, or S3 on an `i3` run.
