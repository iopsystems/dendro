# Engineering Journal

One durable, repository-local record per non-trivial effort. Entry frontmatter
is authoritative for lifecycle status.

The map, if you are new: [what a TSDB has that we do
not](2026-09-12-what-a-tsdb-has-that-we-do-not.md) classifies every absence
as ours or not ours, and links the entries that own each one.

| Opened | Effort | Status |
| --- | --- | --- |
| 2026-12-09 | [Fuzzing the v6 readers and the writer's open](2026-12-09-fuzzing-v6-readers.md) | implemented (cargo-fuzz targets for `open_bytes`, `Archive::open`, `verify`, mutated writer-built files and `ArchiveMut::open`; three findings fixed: an overflow in a record's layout, an empty read past the end of a file that succeeded, and a blob read that allocated up to 10^9 bytes from a small file) |
| 2026-12-09 | [Crash replay: v6 recovery at every block-log entry on ext4 and xfs](2026-12-09-crash-replay.md) | resolved (dm-log-writes recording replayed to every entry after the workload started, 53 to 4,626 points per workload, on ext4 and xfs, kernel 6.12, at ef65025, on the zeros-after-the-log branch at 1913b60, and at 4fb9615 where it merged: every acknowledged tick present at every point before and after recovery, for append, eviction and punch, rebase while writing and at close, kill and reopen, and v5 conversion; positive control failed at 901 to 3,919 points per run, and a second control with the writer's sync removed at 15 of 49 and 3 of 29 points; the harness cannot reach a write torn inside one bio, so a commit kept with the sync marker before it lost is not tested; on the zeros branch a tick's fdatasync is one write and one flush with no FUA entry, read as no journal or log commit; harness reruns on any commit with one command) |
| 2026-12-09 | [Model checking the v6 writer and reader protocol](2026-12-09-model-checking-the-v6-protocol.md) | open (TLA+ model in `spec/tla/` of main at 4fb9615, which keeps zeros after the log, and of the superseded pre-zeros design at ef65025, checked with TLC; six findings, none reproduced in Rust; at 4fb9615: a reader frames an Index written before the length moves; the equal-error rule keeps a `Corrupt` across a changed length; the synced view's capped open never sees the length move; the length returns to a value a reader read (three of five paths hold at 4fb9615, one giving a view that ends before a synced commit; one path is pre-zeros only and one is closed by the `max_len` rule); a power loss that keeps the commit after a sync marker and loses the marker leaves a file no writer opens; the repeated-damaged-record rule counts a record replaced after a failed append and then the same offset punched; mutations of step 6 and `punch_held` give counterexamples, the `written_after` number check does not) |
| 2026-12-02 | [A fixed v5: what rejecting the single-file container would cost](2026-12-02-fixed-v5-reject-arm.md) | superseded 2026-12-02: the owner adopted v6, so the recommendation to keep v5 is not followed; the measurements stay as the record of where v5 fails (every container-level audit finding fixable on v5 without a format version, about 270 lines, finding 1 keeping four caller rules; on Linux no acknowledged tick lost to a SIGKILL during a seal, a checkpoint or `incremental_vacuum`, or to a single EIO at commit; finding 10 confirmed (a kill in the first 127 calls of create, at 51 points tried, leaves an unopenable file) and finding 2 confirmed with two user accounts; proposes a fixed-v5 arm for the v6 measurement; recommends keeping v5 unless the v6 measurement finds v6 ahead on Linux in read or space or one file in every state is a requirement) |
| 2026-11-19 | [Segment encoding: whether Parquet is the right format inside a segment](2026-11-19-segment-encoding.md) | resolved (NO-GO, segments stay Parquet: IPC zstd reads 15–23% faster warm at 0.85–1.27x the bytes, too little to pay for the change; Parquet delta encoding 1.6–8.1x larger; cold I/O at most 7% of a full scan; on a Linux x86 VM, parquet 60 creating a zstd compressor and decompressor per column chunk is over a third of the profiled samples on the syscall table) |
| 2026-11-18 | [One file in every state: an append-only log in place of SQLite](2026-11-18-single-file-log-container.md) | open (probe run: per-tick commit no slower than SQLite on APFS, ext4, xfs, 3.1x faster on APFS; hole-punch retention bounded at 1.0625x (at 20x appended) by writer-side 16 MiB preallocation, chosen for every filesystem; carries the storage audit's findings as requirements; v6 adopted by the owner 2026-12-02 for rezolus 6.0.0: v6 builds write v6 only and convert v4/v5 on open; specified in docs/FORMAT-v6.md with two ordered acceptance gates, resilience then performance and size; built (0.9.0-alpha.1); Gate 1 passed 2026-12-08 on Linux ext4 and xfs and macOS APFS after two library fixes (a `sync` that acknowledged dropped ticks; a conversion cache key holding sidecar ctimes); Gate 2 run 2026-12-09 on ext4 and xfs only, after two library fixes (a hole in every copy; a close that rewrote an unchanged closed file): every criterion passed except W1's timer sum, which counts only timer work run in iterations of its own, with W1's tick median passing only under the reproduction rule; Gate 2 passed 2026-12-09 once the owner accepted 5 placebo failures against a limit of 4 and replaced W1's timer sum with the writer's busy time per trial, which v6 passes; fixed after Gate 2: a close after a rebase with nothing appended writes only `Closed` (§4.4); follow-up: a commit that does not extend the file (FORMAT-v6 §8.1); open: whether a finished recording over 256 MiB live, not rebased at close, is acceptable) |
| 2026-11-18 | [Audit: the file format, the SQLite schema, and how dendro uses SQLite](2026-11-18-storage-audit.md) | open (18 findings and 13 docs items; none to be fixed on the SQLite format, all carried into the single-file container entry as requirements; findings 2 and 10 confirmed on Linux on 2026-12-02) |
| 2026-11-14 | [The live tail: liveness from a watermark, and rows anchored to seals](2026-11-14-the-live-tail.md) | open (A shipped in 0.8.0: a seal deletes its WAL rows in its own transaction, measured no slower on macOS and 45% less time for a batch of 12 streams of 100 rows; D shipped in 0.8.0: eviction keeps live rows; B open, with a copy's loss of a capped seal's unanchored rows fixed by a `SegmentGroup` frame for groups up to 256 MiB; C deferred until B has a design) |
| 2026-11-13 | [Subscriber resume: continuing a copy across a reconnect](2026-11-13-subscriber-resume.md) | implemented (#75–#80; resume on protocol version 2) |
| 2026-10-19 | [Segment indexes out of the segment row, and the encoder told its source](2026-10-19-segment-index-table.md) | implemented (cold N=64 open 2.1-2.2 s to 1.4-1.5 s) |
| 2026-10-19 | [Archive documents: a place for what belongs to the whole archive](2026-10-19-archive-documents.md) | implemented |
| 2026-10-01 | [Writer heartbeat: telling a source being written from one whose writer stopped](2026-10-01-writer-heartbeat.md) | implemented |
| 2026-09-24 | [Read-optimized finished archives: a ladder from today's file to a flat layout](2026-09-24-two-forms-live-and-finalized.md) | open — step 1 (stream summaries) shelved in favour of identity in `caller_rows`; footer evidence revises steps 2 and 3 |
| 2026-09-18 | [Replication: an archive's contents as frames, and the applier that reverses it](2026-09-18-replication-frames.md) | implemented |
| 2026-09-13 | [Schema churn becomes segment churn, and where column identity should live](2026-09-13-schema-churn-and-column-identity.md) | partly resolved (column-set churn fixed; identity churn open) |
| 2026-09-12 | [What a TSDB has that we do not, and which of it is ours to build](2026-09-12-what-a-tsdb-has-that-we-do-not.md) | implemented (all five) |
| 2026-09-12 | [Generations: telling a counter reset from a counter wrap](2026-09-12-generations-reset-versus-wrap.md) | open |
| 2026-09-11 | [Container hardening: failure classes, identity, sessions, and one materialization](2026-09-11-container-hardening.md) | implemented |
| 2026-09-11 | [Segment compaction](2026-09-11-segment-compaction.md) | implemented (18.6x read, 2.37x size; file metadata and caller merge 2026-10-12) |
| 2026-09-11 | [Out-of-order appends are accepted and never read](2026-09-11-out-of-order-appends.md) | partly resolved (loud; backfill open) |
| 2026-09-11 | [One source's bad tick kills the writer for the whole archive](2026-09-11-writer-failure-blast-radius.md) | resolved (container hardening, item 2) |
| 2026-09-11 | [The encoder boundary does not yet earn the crate's generality claim](2026-09-11-encoder-boundary.md) | open |

Two kinds of entry live here. Some record **work**: container hardening and
the survey above are efforts with commits behind them. The rest record a
**gap** — a limitation nobody is building, written down once with a reopen
condition, so that the reason it is hard does not have to be re-derived.

The gap entries came out of an adversarial review on 2026-09-11 that also
found six defects, fixed rather than filed: a read path with no snapshot,
`u64 as i64` at six of seven binding sites, a prune that deleted rows the
encoder had not encoded, `Db::open` silently rewriting the archive, unbounded
`clock_offsets`, and retention unreachable through the supported API. A
second review the same day produced the container-hardening entry, which
resolved the writer blast radius and the loudness half of out-of-order
appends.

`README.md` names the reader-facing gaps under "Known gaps"; `FORMAT.md`
specifies the format itself.
