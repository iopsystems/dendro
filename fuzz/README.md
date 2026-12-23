# Fuzzing the v6 reader and writer open

cargo-fuzz targets for the paths that parse a version 6 file
(docs/FORMAT-v6.md): `Archive::open_bytes`, `Archive::open`, `verify` and
`ArchiveMut::open`. This directory is its own Cargo workspace, outside the
crate's package, and needs a nightly toolchain:

    cargo install cargo-fuzz
    cargo +nightly fuzz run open_bytes

`scripts/fuzz.sh [SECONDS] [TARGET...]` runs each target for a bounded time
from its committed seeds with the limits below; CI runs it for 60 s per
target. A long local run of one target, from the repository root:

    cd fuzz
    cargo +nightly fuzz run mutate corpus/mutate seeds/mutate -- \
        -max_len=256 -rss_limit_mb=2048 -malloc_limit_mb=256 -timeout=10 \
        -max_total_time=1800

Each target returns normally when the library returns `Ok` or one of the
errors a reader may give for a damaged or foreign file: `Corrupt`,
`Evicted`, `NotAnArchive`, `UnsupportedFeature`, `UnsupportedSchema`,
`ReadV5Disabled`, or a `Message` that starts "failed to read". Any other
error panics, as does a panic in the library. `-malloc_limit_mb` and
`-rss_limit_mb` report an allocation sized from a length in the file that
nothing bounded, and `-timeout` a loop that a count in the file drove. The
allocation limit, 256 MiB, is below the largest blob length a record may
give (`MAX_BLOB`, 10^9 bytes); at 2 GiB a read that allocated a blob's
length before checking it against the file went unreported.

The crate is built with `write` and without `read-v5`, the build that
ships. Without `read-v5` a v4 or v5 image is refused with
`ReadV5Disabled`: with it, those images go to SQLite's deserializer, which
is SQLite's parser rather than dendro's. Only the `sim` target needs
`test-support`, which brings the simulation; the fuzz crate's `sim` feature
turns it on, and the `sim` binary requires that feature.

## Targets

| target | input | what it checks |
| --- | --- | --- |
| `open_bytes` | arbitrary bytes, or a compact region file | `Archive::open_bytes`, then a read of every source, stream, segment and its index, live row, caller row and document the catalog lists |
| `open_path` | arbitrary bytes | the same through `Archive::open` of a file holding the bytes |
| `verify` | arbitrary bytes | `verify` at `Depth::Quick` and `Depth::Full` after `open_bytes` |
| `mutate` | seed number, flags, mutations | a valid file a small writer session built, mutated, then the three above; `open_bytes` and `open` must read the same; an unmutated file must read back what its writer's view held, and, for a session with no eviction, prune or segment, exactly the live and caller rows it inserted |
| `writer_open` | seed number, flags, mutations | `ArchiveMut::open` of a mutated file in a temporary directory: a refusal leaves the file's bytes unchanged; an open, once dropped, leaves every item `Archive::open` read before it as it was |
| `sim` | choices | the deterministic simulation of the v6 log's file I/O (`src/archive/v6/sim/`), one writer and readers with crashes and faults, every choice read from the input instead of a seed; see below |

## Region files

A file in fixed regions (docs/FORMAT-v6-regions.md) is at least 4 MiB and
4 KiB long, past what a fuzzer mutates. So `open_bytes`, `open_path` and
`verify` also take one in a compact form: input that starts with the tag
`RGNS` is expanded by `region_pieces` (`fuzz/src/lib.rs`) into a file of
one to four 4 MiB regions, holding the file's first 256 bytes, each
region's first 256 bytes (its header) and each region's log from 4,096
bytes in; every other byte is zero. Input without the tag is the file
itself. The seeds in `seeds/regions/` are written by
`cargo test --lib write_region_fuzz_seeds -- --ignored` from the test
writer of region files, and `a_compact_region_image_reads_as_the_file`
checks that each reads as the file it stands for.

## The mutation targets' input

The first byte picks one of 64 seed files (`fuzz/src/lib.rs`, `build_seed`).
Each is a writer session of one or two sources, ticks of live rows on up to
three streams, sealed segments with and without an index, caller rows,
documents, evictions, prunes and rebases. An odd seed number closes the
session (the file ends in `Index`, `Closed`); an even one stops without
closing, which is the file a killed writer leaves. Seeds are built once per
process.

The second byte's low bit asks for every record's `meta_crc` and tail to be
rewritten after the mutations. Without it nearly every mutation inside a
record fails the meta CRC, and the decoders and the catalog never see the
damaged meta. Blob CRCs are not rewritten.

The rest is a list of 7-byte mutations: a bit flip, a truncation, a zeroed
run of 4 KiB-aligned blocks (what a hole punch leaves), a zeroed range, a
range copied over another place, and a range inserted at another place.

## Seeds

`seeds/files/` holds the 64 seed files, the starting corpus of the
arbitrary-byte targets, with `tests/fixtures/`. Regenerate them after a
format change with

    DENDRO_FUZZ_DUMP_SEEDS=$PWD/seeds/files cargo +nightly fuzz run mutate seeds/mutate -- -runs=0

Each run writes different bytes, because file and source uuids are random.
`seeds/mutate/` holds, for each seed number, the input with no mutation,
with and without the CRC rewrite (`s0`..`s63`, `r0`..`r63`), and the
`mutate` and `writer_open` corpora of the first long runs, minimised with
`-merge=1` (about 1,800 inputs, 32 KB). The byte targets' corpora are not
committed: about 5 MB each, they grow back from `seeds/files/`.

## Reproducing a finding

The seeds are built when a process first needs them, and their file and
source uuids are random, so an artifact from one run replays against seed
files with other uuids. Offsets and lengths are the same, so it usually
reproduces. Two variables help:

- `DENDRO_FUZZ_SEED_CACHE=DIR` stores each seed, and what its writer read
  back, in `DIR` and reuses it, so libFuzzer's `-fork` mode does not build
  the seeds again in every child process, and a replay sees the seeds the
  run saw. Delete the directory after a change to the library: a stale
  cache's expected reads fail `check_seed`.
- `DENDRO_FUZZ_WRITE_FILE=PATH` writes the file a mutation input made to
  `PATH`, for a test in the crate's own suite.

## A finding

`cargo +nightly fuzz tmin TARGET ARTIFACT` minimises the input. A finding is
fixed with a regression test in the crate's own suite, which must fail
before the fix.

## The simulation target

`sim` drives `dendro::sim::run_fuzz`, which says what each input byte
chooses. The journal entry
`docs/journal/2026-12-09-deterministic-io-simulation.md` describes what it
simulates and checks. The target keeps crash images in call order and does
not fail an input on `Corrupt`, so the open findings 1, 3, 4 and 6 in that
entry do not stop it; the other invariants still fail an input. The open
findings that do stop it are finding 5, in adversarial mode (an input
whose first byte is a multiple of 3), and finding 7, in every mode, both
of which lose acknowledged commits. Run it single-threaded (the default):
each input starts its own task threads and joins them.

    cargo +nightly fuzz run --features sim sim -- -max_total_time=600

`scripts/fuzz.sh` does not run it by default; name it to include it.
