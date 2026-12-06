# old-format-helper

Drives released dendro builds from a separate process, so a test of a newer
build can have files written, held open and resumed by an older one:

- `083`: dendro 0.8.3, which writes archive format v5 (WAL-mode SQLite).
- `071`: dendro 0.7.1, which also writes format v5 in WAL mode and takes no
  `-lock` file. Its `Writer` also runs on the rollback-journal copy that
  `vacuum-into` makes.

It is a crate of its own. Its own `[workspace]` table stops cargo looking for
a workspace in parent directories. CI runs cargo only at the repository root,
and `cargo package` skips subdirectories that hold a `Cargo.toml`, so neither
builds it. It depends on
`dendro = "=0.8.3"` and `dendro = "=0.7.1"` from crates.io, both with
`test-support`. Both use rusqlite 0.41, so one SQLite is linked.

```
cd tools/old-format-helper
cargo build --release
cargo test
target/release/old-format-helper <version> <command> ...
```

`<version>` is `083` or `071`. Commands print one record per line on stdout
and errors on stderr with exit status 1.

## Data model

`create` makes N sources, each with M streams named `s0` .. `s{M-1}`. A tick
appends one row to every stream of every source it writes to, at one
timestamp, in one commit. The timestamp is the newest one in the archive plus
one, starting at 1. The row payload is the ASCII text
`<source>:<stream>:<ts>`. Segments are Parquet files with columns `ts`
(Int64) and `payload` (Binary).

## Commands

`create <path> [--sources N] [--streams M]` creates an archive and adds the
sources (default 1 and 1). Prints `SOURCE <id> <streams>` per source. The
sources are left unfinished.

```
old-format-helper 083 create /tmp/a.dendro --sources 2 --streams 3
```

`write <path> --ticks N [--seal-every K] [--finish]` opens the archive with
`Writer::open`, resumes every source, appends N ticks and waits for each
commit before the next. Prints `ACK <source> <stream> <ts>` per row, after
its commit. `--seal-every K` seals every stream after every K ticks.
`--finish` finalizes every source and joins the writer.

```
old-format-helper 083 write /tmp/a.dendro --ticks 100 --seal-every 25 --finish
```

`hold <path> [--source ID] [--beat]` opens a `Writer` (on every source, or on
`--source`), prints `READY`, then reads stdin:

- `tick`: append and commit one tick; prints its `ACK` lines, or one
  `ERR <message>` line.
- `commits`: prints `COMMITS <n>`, the writer's `commits_for_test()`. It
  counts every commit the writer has made, not only ticks.
- `quit` (or end of input): drops the writer without finalizing.

Without `--beat` the helper holds no `SourceWriter`, so 0.8.3 commits no
heartbeat between ticks. With `--beat` it calls `resume_source` for each
source and keeps the handles, so the writer commits a heartbeat every 5 s
while it waits. 0.7.1 beats a source from `resume_source` until the writer
stops, whether or not the handle is kept.

Committing nothing does not leave the main file unchanged: both versions'
writers run `PRAGMA wal_checkpoint(PASSIVE)` every 10 s, which copies
committed WAL frames into the main file. With no source beating, wait more than
10 s after the last tick for a file that no longer changes.

Run one helper writer per file. 0.8.3 refuses a second 0.8.3
`Writer::open` through its `-lock` file; 0.7.1 takes no lock, so a 0.7.1
writer is admitted alongside either version, and the two can collide on a
timestamp (see Acknowledgement).

`hold` and `resume` do not refuse a source that `write --finish` finalized:
a tick appends rows to it and leaves it marked complete, which a real
writer does not produce.

```
printf 'tick\ntick\ntick\nquit\n' | old-format-helper 083 hold /tmp/a.dendro
```

`resume <path> --source ID [--beat]` calls `resume_source` for that source
(clearing `complete`, recording a writer session, and refusing timestamps at
or below the source's newest), then behaves as `hold` on it. The handle is
dropped after the call unless `--beat` is given; in 0.7.1 the source keeps
beating anyway.

```
printf 'tick\nquit\n' | old-format-helper 083 resume /tmp/a.dendro --source 1
```

`writer-first <path> [--sources N] [--streams M] [--ticks K]` calls
`Writer::open` before anything else opens the file, prints `OPENED`, resumes
sources 1 to N (default 1) with M streams each (default 1), appends K ticks
(default 1) and prints their `ACK` lines. `write`, `hold` and `resume` read
the archive read-only before `Writer::open`, so a test of what that open does
with a file another process holds would see the read-only open fail first.
The sources are not read from the file, so they must match it.

```
old-format-helper 083 writer-first /tmp/a.dendro --sources 2 --streams 3 --ticks 1
```

`vacuum-into <src> <dest>` writes a `vacuum_into` copy of `src`. The copy is
a rollback-journal file even when `src` is WAL. `dest` must not exist.

```
old-format-helper 071 vacuum-into /tmp/a.dendro /tmp/copy.dendro
```

`read <path>` prints `ROW <source> <stream> <ts> <hex payload>` for every row
of every stream, sorted, sealed segments and live WAL tail together. It works
on a file another process holds.

```
old-format-helper 083 read /tmp/a.dendro
```

## Acknowledgement

A tick is acknowledged when the writer's commit count has advanced across a
barrier and its error slot is empty. Neither version returns an error to the caller
for a dropped tick: it logs a warning and the commit count does not advance.
A fatal writer error sets the error slot. While a source is beating (`--beat`, or 0.7.1 `resume`), a heartbeat
that commits between the two barriers also advances the count, so then an
`ACK` does not prove the tick committed. Use `hold` without `--beat` where
every `ACK` must be a committed tick.

A tick that did not commit prints `ERR`, and the next tick takes the
timestamp after the newest one in the file.

With two 0.7.1 writers on one file, a tick prints `ERR` when its rows collide
on (source, stream, timestamp) with rows the other writer committed and has
not sealed. Rows the other writer has sealed are no longer in the WAL table,
so the tick commits and prints `ACK`, but no read returns those rows. If a
tick covers several sources and only some collide, the others commit, the
commit count advances, and the helper prints `ACK` lines for every source,
including the sources whose rows were dropped. The payload does not say
which writer wrote a row, so `read` cannot tell an acknowledged row from the
other writer's row at the same timestamp.

Both versions' writer connections commit at `synchronous=FULL`, and the
count advances only after the commit returns, so an acknowledged tick is on
disk when its `ACK` lines print.

## Pinned versions

The two crates are pinned with `=`, because the helper is a stand-in for
those exact releases. A newer 0.8.x writes a different file.
