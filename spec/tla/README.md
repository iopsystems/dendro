# TLA+ model of the v6 writer and reader protocol

`V6.tla` models the single-file log of `docs/FORMAT-v6.md`: one writer
process and reader processes sharing one file, with crashes. TLC checks it
over every interleaving of a small model. `Rebase.tla` models the rebase
(§10.6) and its incremental form.

The model's findings and the run results are in
`docs/journal/2026-12-09-model-checking-the-v6-protocol.md`.

## Running it

TLC is in `tla2tools.jar` from the tlaplus GitHub releases, version 1.8.0
("The Clarke"), SHA-256
`28db9aefb82351b746c3d87cfab58a9c82ae704ebcc9ee7544b79e68462d6f1b`. Keep it
outside the repository:

```
mkdir -p ~/.cache/tla
gh release download v1.8.0 -R tlaplus/tlaplus -p tla2tools.jar -D ~/.cache/tla
shasum -a 256 ~/.cache/tla/tla2tools.jar
```

Java 11 or later runs it (checked with OpenJDK 26). From this directory:

```
./run.sh main.cfg            # one config
./run.sh all                 # every config, with the result each should give
```

`run.sh` runs `java -XX:+UseParallelGC -cp ~/.cache/tla/tla2tools.jar
tlc2.TLC -workers auto -config <cfg> V6.tla` (or `Rebase.tla`), writes TLC's
output to `out/<cfg>.log`, and prints a one-line summary per state of any
counterexample (`tools/trace.py`). Run times and state counts are in the
table below and in the journal entry.

## Configs

CONFIG_TABLE

## What `V6.tla` models

MODEL_TEXT
