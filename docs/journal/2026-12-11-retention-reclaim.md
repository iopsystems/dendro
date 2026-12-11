---
status: implemented
opened: 2026-12-11
updated: 2026-12-11
---

# Requiring 1 MiB before the post-retention Index

The background `Writer` called `ArchiveMut::reclaim` after every successful
retention pass. That method requests an `Index` whenever any whole block
is punchable. With source metadata of about 708 KB, each request appended
about 744 KB of metadata to reclaim as little as one filesystem block.

The automatic retention helper now waits for at least 1 MiB of punchable
whole blocks, summed across runs. It uses §10.3's existing `PUNCH_RUN`
constant. The regular index cadence is unchanged. Explicit
`ArchiveMut::reclaim` calls keep their existing behaviour. Clean close now
calls that method directly because it previously shared the automatic
retention helper.

## Why the replay wrote more indexes than the live buffer

The extra retention pass is not the cause. The replay uses one pass per
tick. rezolus hindsight's storage adapter (metriken-storage, outside this
repository) uses two: ordinary streams at the cutoff, then
occupant streams at a cutoff lagged by 300 seconds. Replacing the replay's
single pass with those two passes changed the measured Index count only
slightly.

The seal phases explain most of the difference. The replay assigns a first
seal at `1 + i * 300 / stream_count`, then repeats every 300 ticks. The
adapter uses `SegmentAccount::open_first`: 64 hashed buckets put first
seals between about 150 and 300 seconds, followed by full 300-second
segments. This groups seals into about half of each cycle. Tick records
cannot die until all the streams whose rows they hold have sealed past
them. The grouped schedule retires more tick records together, with fewer
separate opportunities to request an Index after retention.

A control replaced only the replay's first-seal phase with
`1 + ceil(300 - 300 * stagger_bucket(stream, source_key) / 128)`.
All subsequent intervals stayed at 300 ticks. Counts below are direct
counts of successful Index appends in ticks 901 through 1,800 on the
baseline build, with a 900-tick retention window.

| First-seal phases | Retention passes per tick | Index records in 900 ticks | Index records per synthetic hour |
| --- | ---: | ---: | ---: |
| Uniform over 300 ticks | 1 | 493 | 1,972 |
| Uniform over 300 ticks | 2 | 483 | 1,932 |
| Policy hash over about 150 ticks | 1 | 275 | 1,100 |
| Policy hash over about 150 ticks | 2 | 251 | 1,004 |

Repeating the uniform single-pass, uniform two-pass and policy two-pass
controls against the library as of fb567ff counted the same 493, 483 and
251 indexes, so library changes since then do not explain the difference in
these controls. The ring-mode design work reported 407 Index records from
an uncommitted print; that run was not reproduced. Its other figure, 493
retention calls that appended more than 600 kB, matches the 493 direct
Index count here.

The last control is about one Index every 3.6 synthetic ticks. Gate 2's
I3 run (`rezolus hindsight` for 4 hours;
[2026-11-18-single-file-log-container.md](2026-11-18-single-file-log-container.md),
"S3 (I3)") wrote about one every four seconds, inferred by subtracting
estimated tick and segment bytes from log growth. It was not a direct
record count. The control explains the approximate factor of two; it does
not establish an exact I3 count. The replay uses constant segment sizes,
synthetic row emission and one fixed source identity. I3 had real rows,
sparse occupant streams, different source identities and seals driven by
wall time and the byte and row caps.

## Measurement

The input is the four-hour recording used by Gate 2's I4 (same entry,
"Inputs"; SystemsLab artifact 01a25914-2660-7313-0a15-88e59018aac6),
extracted outside the repository. Its SHA-256 is
`d7b8eb2331f70d922f20cbb67619bb39d8433fc210056f67e1e0ecbd7f71c299`.
The machine was a Mac with APFS and 4,096-byte filesystem blocks. The
baseline is b5f87cd; the changed implementation is 5c992d2. Both use
[`replay_writer`](2026-12-11-retention-reclaim/probe/src/bin/replay_writer.rs),
built against the respective library source.
The threshold comparison keeps the original uniform seal schedule and
single retention pass.

Each tick advances the synthetic timestamp by one second. The 15-minute
window runs 1,800 ticks and counts the last 900. The four-hour window runs
28,800 ticks and counts the last 14,400. Sizes are the writer's final
`space_stats`, taken before close, including its preallocation. These
are byte counts, not execution-time measurements.

| Retention | Build | Appended bytes per synthetic hour | Index records per synthetic hour | End allocated bytes | End apparent bytes |
| --- | --- | ---: | ---: | ---: | ---: |
| 15 minutes | Before | 1,899,469,664 | 1,972 | 52,543,488 | 595,626,784 |
| 15 minutes | After | 682,447,680 | 336 | 54,218,752 | 293,616,536 |
| 4 hours | Before | 1,582,115,592 | 1,014.5 | 357,748,736 | 5,754,589,072 |
| 4 hours | After | 804,457,372 | 305 | 330,240,000 | 2,659,191,624 |

Append bytes fell by 64.1% at 15-minute retention and 49.2% at four-hour
retention. Index counts fell by 83.0% and 69.9%. The 15-minute endpoint's
allocated size rose by 1,675,264 bytes; the change reduces appends and does
not promise a smaller allocated size at every sample.

End apparent size depends on when the last rebase ran, and a rebase while
writing runs only while live bytes are at most 256 MiB (FORMAT-v6 §10.6).
The four-hour apparent sizes are one sample of that cycle, not a measure of
the change.

The probe's original log-end subtraction is insufficient when a rebase
replaces the file. Both four-hour runs rebased during the measured half.
The reported append totals instead sum successful record lengths in
`append_moving` and `write_marker`, including the rebase's copied commits,
Index and the old file's Superseded record. They exclude preallocation,
rewrites of existing bytes, file magic and the new file's fixed header.
Index counts include indexes appended during the rebase. Close is outside
the measurement. The probe's count of calls exceeding 600 kB is not an
Index count: one call can append other records or several indexes.

## Reproducing the counts

The [probe](2026-12-11-retention-reclaim/probe) is a standalone crate whose
`dendro` path dependency is this repository. To measure another library
checkout, change that path. Keep the build output in the caller's
`CARGO_TARGET_DIR`. The
[record-count patch](2026-12-11-retention-reclaim/record-count.patch)
adds identical instrumentation to each library build. Remove that patch
after saving the executable.

From the probe directory, build before and after the library change:

```sh
cargo build --release --bin replay_writer
cp "$CARGO_TARGET_DIR/release/replay_writer" "$MEASURE_DIR/replay_writer-before"
# Repeat the build with the changed library, saving replay_writer-after.
```

`MEASURE_DIR` names the external directory containing `input/src.dendro`
and the saved executables. Run both executables from the probe directory:

```sh
for build in before after; do
    DENDRO_MEASURE_INDEX=1 "$MEASURE_DIR/replay_writer-$build" \
        "$MEASURE_DIR/input/src.dendro" 1800 108000 900 \
        "$MEASURE_DIR/$build-15m.dendro" \
        > "$MEASURE_DIR/$build-15m.out" 2> "$MEASURE_DIR/$build-15m.trace"
    DENDRO_MEASURE_INDEX=1 "$MEASURE_DIR/replay_writer-$build" \
        "$MEASURE_DIR/input/src.dendro" 28800 108000 14400 \
        "$MEASURE_DIR/$build-4h.dendro" \
        > "$MEASURE_DIR/$build-4h.out" 2> "$MEASURE_DIR/$build-4h.trace"
done
```

Between `MEASURE_BEGIN` and `MEASURE_END`, sum the last field of each
`MEASURE_RECORD kind bytes` line for appended bytes, and count kind 3 for
Index records. Multiply by 4 for the 15-minute run and divide by 4 for the
four-hour run to get hourly values. `REPLAY_TWO_PASSES=1` selects the
adapter's two retention passes. `REPLAY_POLICY_STAGGER=1` selects the hash
control. Leave both unset for the threshold comparison.

## Verification

`retention_waits_for_a_mib_before_writing_an_index` drives the threaded
Writer through two retention passes on a real file. The first makes
536,576 bytes punchable and appends no Index. The second reaches exactly
1,048,576 bytes and appends one Index, freeing that amount. It counts
actual appended records and samples stats through the writer's channel,
after the reclaim has completed.

Removing the threshold fails the first pass's zero-Index assertion.
Changing `>=` to `>` fails the second pass's one-Index assertion.
Restoring the implementation passes.

These gates passed at 5c992d2:

```sh
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-features
cargo test --features write,test-support sim
RUSTDOCFLAGS="-D warnings" cargo doc --all-features --no-deps
```

The all-features gate passed 751 tests with 12 ignored. The simulation
gate passed 28 tests with one ignored.
