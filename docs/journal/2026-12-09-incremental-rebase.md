---
status: open
opened: 2026-12-09
updated: 2026-12-09
---

# The incremental rebase: archives over 256 MiB live, rebased in steps

## Goal

FORMAT-v6 §10.6 rebased in one pause, so the rebase while writing and the
rebase at close were limited to 256 MiB of live bytes. Gate 2
([2026-11-18-single-file-log-container.md](2026-11-18-single-file-log-container.md),
"Gate 2 results") measured I2 recordings growing about 41 MB of live bytes
an hour, so they pass 256 MiB after about 6.5 hours; at 4 hours their
apparent size was about 12 times their live bytes, and by linear
extrapolation (not measured) a 24-hour recording ends at about 12 GB
apparent for about 1 GB live. The owner decided on 2026-12-09 to build a
rebase that copies in bounded steps rather than first measuring or making
exports dense.

## Design

Implemented in `src/archive/store/dense.rs` (`Incremental`) and
`src/archive/store/space.rs` (`Build`, `build_step`, `build_finish`); the
format text is FORMAT-v6 §10.6, "The incremental rebase".

- The writer holds the rebase between messages: the new file's writer on
  `<path>.dendro-rebase` with its lock, and a map from each copied segment
  to the archive's references to its data and index.
- A step adds new sources, streams and document revisions, drops segments
  the archive dropped since they were copied, and copies up to
  `step_bytes` (64 MiB) of segments the copy lacks. Sealed segments and
  document revisions do not change once written.
- The final step runs once less than `step_bytes` is left. It restates
  what can change in place (segment indexes, identity, origin, heartbeat,
  completeness, floors, clock observations, bounds, live rows, caller
  rows), compares the copy's catalog with the archive's, and renames.
- A close with a rebase in progress runs its final step, whatever the live
  bytes, when at most 256 MiB of segments are left to copy; otherwise it
  abandons it. A close with none keeps the 256 MiB limit on live bytes.
- The trigger while writing is apparent > max(1 GiB, 2 × live), with no
  live-bytes limit (it was max(1 GiB, 16 × live) and at most 256 MiB live).

## Trigger options (for the owner)

At I2's rates (Gate 2: about 490 MB/h appended, 41 MB/h of it live), what
each candidate costs. Computed from Gate 2's rates, not measured:

| Trigger | File at close (24 h, ~1 GB live) | Rebase writes per hour |
|---|---|---|
| max(1 GiB, 16 × live), the old one, with no live limit | never fires for I2 (apparent stays ~12 × live): ~12 GB | 0 |
| max(1 GiB, 2 × live) (implemented) | at most ~2 GB | ~ the bytes that are not live, ~450 MB/h |
| apparent − live > 1 GiB | at most ~2 GB | ~live × 450 MB / 1 GiB: 0.4 GB/h at 1 GB live, growing with live |
| punched ≥ 25% of apparent (the close condition, while writing) | ~1.33 × live | ~3 × the bytes that are not live, ~1.35 GB/h |

With factor k, each rebase copies live bytes L and removes at least
(k − 1) × L, so rebases write at most 1/(k − 1) of the bytes that become
not live. At k = 2 that is at most the bytes appended. The absolute
threshold writes less while live is under 1 GiB and more above it. A
standing build that copies every segment as it is sealed and renames only
at close would write only the segments again (~41 MB/h) and close dense,
but would hold a second copy of the live bytes on disk for the whole
recording; it is not implemented.

Disk while a rebase runs: the temporary file holds up to the live bytes,
plus the segments retention evicts during the build (dropped from the copy
and punched after its index).

## Measurement plan (written before running)

`irbench` ([bench/](2026-12-09-incremental-rebase/bench/src/main.rs)): one
source, 32 streams, one 4,096-byte pseudo-random row per stream per tick
(131 KB a tick), each stream sealed every 300 ticks (staggered), segments
of every 11th byte of their rows. I2 appended about 135 KB of ticks a
second and grew about 41 MB/h live; this does the same per tick at 20
ticks a second, so live grows about 14 MB a minute and passes 256 MiB after
about 19 minutes. 45 minutes per run. Spec
[run.toml](2026-12-09-incremental-rebase/run.toml): SystemsLab
iop-aws instance, tag `ec2-c7i-xlarge`, a fresh ext4 or xfs on a 24 GiB
loop device with `--direct-io=on` backed by the root EBS volume, as Gate 2.
Two sets per filesystem. Library defaults: 64 MiB steps, 5 s budget,
trigger max(1 GiB, 2 × live).

Predictions:

1. Live bytes at the end: 600 to 700 MB.
2. The longest step pause (`rebase_ms` of `"rebase":"step"` lines): about
   0.3 to 0.4 s (64 MiB at Gate 2's 172 to 221 MB/s), under 1 s in every
   run, and not growing with live bytes. Refuted by any step over 5 s, or
   step pauses late in the run (over 256 MiB live) clearly longer than
   early ones.
3. The longest final-step pause: under 1.5 s (about 40 MB of live rows,
   under 64 MiB of segments, index, sync, rename). Refuted by any over 5 s.
4. Close time: under 1.5 s. With live over 256 MiB and, most likely, no
   rebase in progress at the end, the close does not rebase.
5. At close, apparent at most max(1 GiB, 2 × live) plus what one message
   appends; allocated about live plus one 16 MiB preallocation chunk;
   apparent / live at most about 2 (Gate 2's I2 at 4 h: about 12).
6. No tick dropped, no rebase skipped.

## Results

Pending.
