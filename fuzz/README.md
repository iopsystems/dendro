# Fuzz targets

`sim`: the deterministic simulation of the v6 log's file I/O
(`src/archive/v6/sim/`), with every choice read from the fuzz input
instead of a seed. The journal entry
`docs/journal/2026-12-09-deterministic-io-simulation.md` describes what
it simulates and checks.

```sh
cargo install cargo-fuzz
cargo +nightly fuzz run sim -- -max_total_time=600
```

A crash writes its input under `fuzz/artifacts/sim/`; rerun it with
`cargo +nightly fuzz run sim fuzz/artifacts/sim/<file>`.
Run the binary single-threaded (the default): each input starts its own
task threads and joins them.
