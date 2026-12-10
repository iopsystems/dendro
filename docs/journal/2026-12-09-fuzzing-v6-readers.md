---
status: implemented
opened: 2026-12-09
updated: 2026-12-09
---

# Fuzzing the v6 readers and the writer's open

## Goal

Feed arbitrary and damaged whole files to the paths that parse a version 6
file (docs/FORMAT-v6.md): `Archive::open_bytes`, which on wasm32 parses
files users upload (§12.4), `Archive::open`, `verify`, and
`ArchiveMut::open`. Before this, the proptests in `src/archive/v6/` round
tripped record and operation encodings, and tests covered named
corruptions (torn tails, CRC mismatches, a punched range). Nothing gave a
reader a whole file it had not been written to expect.

The requirement on every target: return `Ok` or a documented error
(`Corrupt`, `Evicted`, `NotAnArchive`, `UnsupportedFeature`,
`UnsupportedSchema`, `ReadV5Disabled`, or `Message("failed to read ...")`),
and never panic, allocate without bound, or loop without bound.

## What was built

`fuzz/`, a cargo-fuzz crate in its own workspace and outside the package
(`fuzz/README.md` has the commands). Five targets:

- `open_bytes`, `open_path`: arbitrary bytes, opened in memory or from a
  file, then a read of everything the catalog lists (sources, metadata,
  clock offsets, every stream's segments, indexes, live rows and bound,
  every caller-row stream, every document and its history).
- `verify`: `verify` at both depths after `open_bytes`.
- `mutate`: one of 64 files that small writer sessions build (sources,
  ticks, segments with and without indexes, caller rows, documents,
  evictions, prunes, rebases; closed or left as a killed writer leaves
  it), mutated by bit flips, truncation, zeroed 4 KiB blocks, zeroed
  ranges, and copied or inserted ranges. Then both opens, reads and
  verify. The two opens must return the same thing. An unmutated file
  must read back what the writer's own view held and, for a session with
  no eviction, prune or segment, exactly the rows it inserted.
- `writer_open`: `ArchiveMut::open` of a mutated file. A refusal must leave
  the file's bytes unchanged; an open, once dropped, must leave every item
  a reader read before it as it was.

The fuzz crate is built without `read-v5`. With it, a v4 or v5 image goes
to SQLite's deserializer, which is SQLite's parser rather than dendro's.

### Getting past the checksums

Every length and count a decoder reads sits inside a record meta that
CRC32C covers. Random mutation almost never produces a meta whose CRC
matches, so the first version of the targets tested the framing and
nothing behind it. Measured: with the bound in `codec::Get::count`
removed, `open_bytes` ran 239,108 inputs in 120 s without finding the
unbounded allocation that follows.

The mutation targets therefore take a flag that rewrites every record's
`meta_crc` (both copies) and tail after mutating (`reframe` in
`fuzz/src/lib.rs`), so a damaged meta reaches the decoders and the
catalog. With the same bound removed, `mutate` reported
`malloc(23622320160)` within 180 s. Blob CRCs are not rewritten, so a
damaged blob still fails its CRC. Inputs without the flag test the framing
and the meta CRC checks.

## Findings

Three, all fixed, each with a test in `tests/fuzz_regressions.rs` (or a
unit test beside the code) that failed before the fix.

1. **`Layout::of` overflowed** (`src/archive/v6/record.rs:86` before the fix).
   A head whose `body_len` brings the record's end within 8 of `u64::MAX`
   overflowed `align8`'s `div_ceil(8) * 8`. With overflow checks (a debug
   build) the open's log search panicked; in a release build the value
   wrapped to 0 and the record then failed its tail check. Reachable from
   `open_bytes`, `Archive::open` and `ArchiveMut::open`. Found by `verify`
   in its first minutes; the minimised input is 216 bytes.
2. **An empty read past the end of a file succeeded**
   (`src/archive/v6/io.rs`, `ReadAt for File`). std's
   `read_exact_at` returns `Ok` for an empty buffer at any offset; the
   slice's read fails it, as the trait's contract says. So a zero-length
   blob that a damaged index placed past the end of the file read as an
   empty document body through `Archive::open` and as `Corrupt` through
   `open_bytes`. Found by `mutate`'s comparison of the two opens.
3. **A blob read allocated its length before checking it**
   (`read_ref`, `src/archive/store/mod.rs`, and the writer's carry in
   `src/archive/v6/writer.rs`). A `Ref` decoded from an index is
   bounded by `MAX_BLOB` (10^9 bytes) and not by the file's length, and
   `read_ref` allocated it before reading. A 3,863-byte file made each
   `documents` call allocate 889,192,457 bytes, through `open_bytes` and
   `Archive::open`. `ReadAt::read_vec_at` now checks the range against the
   source's length before allocating for a read over 1 MiB. Not found at
   the 2 GiB `-malloc_limit_mb` the runs started with, because `MAX_BLOB`
   is under it; found within 5 minutes at 256 MiB, which the script and
   README now use. The test covers `read_ref`; the carry's check rests on
   reading the code, because the carry runs only when live records total
   more than 64 MiB and no fixture reaches that.

## Allocation and loop bounds, by reading the code

Every length or count read from the file that sizes an allocation or a
loop, with the three fixes applied:

- Record meta: `meta_len <= MAX_META` (1 GiB), and `read_frame` checks the
  whole record lies inside the file before `Frame::verify` allocates the
  meta. Bounded by the file length.
- Counts in commit metas and index sections: all 21 calls of
  `Get::count(what, min_size)` in `ops.rs`, `index.rs` and `codec.rs`
  pass a positive `min_size` and refuse `n * min_size` over the meta bytes
  left, so `Vec::with_capacity(n)` and the `for _ in 0..n` loops are
  bounded by the meta length. `index::archive_identity` reads a raw
  `section_count` but consumes at least 6 bytes per iteration or returns.
- Strings and byte fields: `Get::bytes` takes `n` bytes from the meta or
  fails.
- Blobs in a commit: `decode_commit` refuses one outside the record's
  body, so `blobs_check` in `log.rs` reads at most the file.
- Blobs named by an index (`Ref`): bounded by `MAX_BLOB` only; finding 3.
- Search and verify buffers: `SEARCH_CHUNK`, `verify.rs`'s `CHUNK` and
  `space.rs`'s `SCAN_CHUNK` are constants.
- Open's search for the end of the log charges every meta and blob byte it
  checks against a budget proportional to the file length (`Search::charge`
  in `log.rs`), so nested record-shaped bytes end in `Corrupt`, not a long
  loop.
- Retry loops (`REOPENS`, `ATTEMPTS`, the carry's 64 passes) are constants.

## Runs

On an Apple M4 Max (16 cores), APFS, rustc 1.102.0-nightly (8eb778d04
2026-11-12), cargo-fuzz 0.13.2. Every run used the library as it was
before the writer kept zeros after the log (FORMAT-v6.md §10.1); the fixes
were then rebased onto that change, and a 45 s smoke run of `mutate`,
`writer_open` and `open_path` on the result found nothing. Every run used
`-rss_limit_mb=2048` and `-timeout=10`, and libFuzzer's `-fork=3` with
`-ignore_crashes`, `-ignore_ooms` and `-ignore_timeouts`, so one finding
did not end it. The exception is `mutate` and `writer_open` in run 1,
which ran as three `-jobs` workers, before the seed cache made fork mode
fast enough. `open_bytes`, `open_path` and `verify` started from the 64
seed files and `tests/fixtures/` with `-max_len=16384`; `mutate` and
`writer_open` from the seed numbers with `-max_len=256`.

| run | library | malloc limit | length | result |
| --- | --- | --- | --- | --- |
| 1 | no fixes | 2 GiB | about 12 min | finding 1 (`verify`, within 2 min), finding 2 (`mutate`, twice) |
| 2 | fix 1 | 2 GiB | 2 min, stopped for fix 2 | nothing new |
| 3 | fixes 1 and 2 | 2 GiB | 20 min, stopped for fix 3 | nothing |
| side | fixes 1 and 2 | 256 MiB | 5 min, `mutate` only | finding 3 |
| 4 | all three fixes | 256 MiB | 2,110 s per target | nothing |

Run 4, the run of the final library code, per target:

| target | inputs run | final corpus | crashes, OOMs, timeouts |
| --- | --- | --- | --- |
| `open_bytes` | 1,500,714 | 619 | 0 |
| `open_path` | 559,356 | 570 | 0 |
| `verify` | 1,882,890 | 579 | 0 |
| `mutate` | 487,859 | 1,621 | 0 |
| `writer_open` | 156,028 | 1,176 | 0 |

Each of these is one run, so a finding that needs more than about half a
million inputs of `mutate` or 150,000 of `writer_open` may remain.
`open_bytes`, `open_path` and `verify` reach little past the record
framing, because their inputs rarely carry a valid meta CRC. `open_bytes`
reported 3,855 covered edges 22 s into run 1 and 3,992 at the end of run
4, while `mutate`, a separate binary over the same library, reported about
7,000.

Two harness changes came after run 4 and its review: `reframe` itself
overflowed on the same `body_len` as finding 1 (a harness panic that would
have been reported as a library finding), and `writer_open` gained the
positive control `mutate` had, that an unmutated file opens for writing
and reads back what was written. Run 5 ran `mutate` and `writer_open` for
600 s each on the changed harness: 232,811 and 74,819 inputs,
nothing found.
Before it, `writer_open` was checked against a library whose
`ArchiveMut::open` refused every file, and reported "a valid file was
refused" on the unmutated seeds.

The minimised corpora of `mutate` and `writer_open` are committed in
`fuzz/seeds/mutate/`; those of the byte targets, about 5 MB each, are not.

## Not covered

- v4 and v5 images: the crate is built without `read-v5`.
- Blob CRCs are not rewritten, so a damaged blob whose CRC matches (a
  writer bug rather than damage) is not generated.
- `Archive::refresh` against a file changing under the reader, and the
  rebase-following paths of a path reader.
- The streaming `Writer` and its checkpoint thread; `writer_open` covers
  `ArchiveMut::open` and its close, not appends after the open.
- `writer_open` runs at 20 to 40 inputs a second, summed over three
  workers, because every writer close is a full sync; on macOS that is
  `F_FULLFSYNC`.

## Open

- Whether a `Ref` decoded from an index should be checked at open against
  the end of the log, not the file's length: a file a writer has open, or
  one a killed writer left, is longer than its log by the zeros written
  after it (FORMAT-v6.md §10.1). Today a range past the end fails at the read, as
  `Corrupt`, after finding 3's check; at open it would make the whole
  index invalid and send open to an older one (§4.2), which is a format
  decision rather than a local fix.
- An empty read of a file now costs an `fstat`, so reading a stream of N
  zero-length live rows makes N `fstat` calls. Not measured.
- The CI job pins nightly-2026-11-13 (rustc 8eb778d04 2026-11-12) and
  cargo-fuzz 0.13.2, the versions the runs used; moving them is a manual
  change.
