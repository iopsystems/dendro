#!/bin/sh
# Run TLC on one config (./run.sh zeros_faults.cfg [workers]) and summarise
# any counterexample. TLA2TOOLS overrides the jar's path, TLC_HEAP the
# Java heap (default 24g). TLC runs with -noGenerateSpecTE (no trace spec
# files) and -metadir out/<config>.states, which is removed after the run.
# ./run.sh all [workers] runs every config in expected.txt, one at a time,
# and compares each result with the one expected.txt gives.  It skips the
# rows marked "stopped" in a third column (runs stopped by hand or at a
# time cap, whose result is the expectation, not a finished run); set
# RUN_STOPPED=1 to run them too, with no time limit.
set -e
cd "$(dirname "$0")"
# ./run.sh classify <log> prints what a TLC log shows: the violated
# invariant or temporal property (the first one named, when TLC reports
# two at once), "pass" when TLC finished with no error,
# or "error" for any other error (a false assumption, a parse error, a
# deadlock) or a run that did not finish.
classify() {
    first=$(grep -m 1 '^Error:' "$1" || true)
    if [ -z "$first" ]; then
        grep -q '^Finished in' "$1" && echo pass || echo error
        return
    fi
    got=$(echo "$first" |
        sed -n -E 's/^Error: (Invariant|Temporal propert(y|ies)) ([A-Za-z0-9_]+) .*(is|was|were) violated.*/\3/p')
    echo "${got:-error}"
}
if [ "$1" = classify ]; then
    classify "$2"
    exit 0
fi
if [ "$1" = all ]; then
    grep -v '^#' expected.txt | while read -r name want mark; do
        if [ "$mark" = stopped ] && [ -z "$RUN_STOPPED" ]; then
            echo "skip $name: stopped (expected $want)"
            continue
        fi
        ./run.sh "$name.cfg" "${2:-auto}" > /dev/null
        got=$(classify "out/$name.log")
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
case "$name" in rebase*) spec=Rebase.tla ;; reg_*) spec=Regions.tla ;; esac
mkdir -p out
java -XX:+UseParallelGC -Xmx"${TLC_HEAP:-24g}" -cp "$JAR" tlc2.TLC -noGenerateSpecTE -workers "$workers" \
    -config "$name.cfg" -metadir "out/$name.states" "$spec" > "out/$name.log" 2>&1 || true
rm -rf "out/$name.states"
grep -E "^Error:|states generated,|^Finished in" "out/$name.log" || true
echo "result: $(classify "out/$name.log")"
if grep -q "^Error:" "out/$name.log"; then
    case "$name" in reg_*) tr=rtrace.py ;; *) tr=trace.py ;; esac
    python3 -I tools/$tr "out/$name.log" > "out/$name.trace"
    echo "trace: out/$name.trace"
fi
