#!/bin/sh
# Run TLC on one config (./run.sh d16_faults.cfg [workers]) and summarise
# any counterexample. TLA2TOOLS overrides the jar's path.
set -e
cd "$(dirname "$0")"
JAR="${TLA2TOOLS:-$HOME/.cache/tla/tla2tools.jar}"
cfg="$1"
name="$(basename "$cfg" .cfg)"
workers="${2:-auto}"
spec=V6.tla
case "$name" in rebase*) spec=Rebase.tla ;; esac
mkdir -p out
java -XX:+UseParallelGC -Xmx24g -cp "$JAR" tlc2.TLC -workers "$workers" \
    -config "$name.cfg" -metadir "out/$name.states" "$spec" > "out/$name.log" 2>&1 || true
rm -rf "out/$name.states"
grep -E "^Error: (Invariant|Temporal|Action)|states generated,|^Finished in" "out/$name.log" || true
if grep -q "^Error:" "out/$name.log"; then
    python3 -I tools/trace.py "out/$name.log" > "out/$name.trace"
    echo "trace: out/$name.trace"
fi
