#!/bin/sh
# Run TLC on one config (./run.sh d16_faults.cfg [workers]) and summarise
# any counterexample. TLA2TOOLS overrides the jar's path.
# ./run.sh all [workers] runs every config in expected.txt, one at a time,
# and compares each result with the one expected.txt gives.
set -e
cd "$(dirname "$0")"
if [ "$1" = all ]; then
    grep -v '^#' expected.txt | while read -r name want; do
        "$0" "$name.cfg" "${2:-auto}" > /dev/null
        got=$(sed -n 's/^Error: [A-Za-z]* \([A-Za-z]*\) is violated.*/\1/p' "out/$name.log" | head -1)
        if [ -z "$got" ]; then
            grep -q "^Finished in" "out/$name.log" && got=pass || got=error
        fi
        [ "$got" = "$want" ] && v=ok || v=UNEXPECTED
        echo "$v $name: $got (expected $want)"
    done
    exit 0
fi
JAR="${TLA2TOOLS:-$HOME/.cache/tla/tla2tools.jar}"
cfg="$1"
name="$(basename "$cfg" .cfg)"
workers="${2:-auto}"
spec=V6.tla
case "$name" in rebase*) spec=Rebase.tla ;; esac
mkdir -p out
java -XX:+UseParallelGC -Xmx24g -cp "$JAR" tlc2.TLC -noGenerateSpecTE -workers "$workers" \
    -config "$name.cfg" -metadir "out/$name.states" "$spec" > "out/$name.log" 2>&1 || true
rm -rf "out/$name.states"
grep -E "^Error: (Invariant|Temporal|Action)|states generated,|^Finished in" "out/$name.log" || true
if grep -q "^Error:" "out/$name.log"; then
    python3 -I tools/trace.py "out/$name.log" > "out/$name.trace"
    echo "trace: out/$name.trace"
fi
