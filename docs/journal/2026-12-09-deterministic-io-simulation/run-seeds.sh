#!/usr/bin/env bash
# Run simulation seeds in parallel: run-seeds.sh <mode> <first> <count> [jobs]
# <mode> is adversarial, ext4 or xfs. Prints one line per seed, ending in
# the layout it ran (SIM_LAYOUT, linear by default); a failing seed prints
# its violations. Exits non-zero when any seed failed, and when the seed
# lines printed are not one per seed asked for (a build that failed, or a
# stale binary that does not run the seeds).
set -euo pipefail
mode=$1 first=$2 count=$3 jobs=${4:-8}
cd "$(git rev-parse --show-toplevel)"
# SIM_BIN names a test binary to run instead of building one: a copy taken
# before a long sweep, so that edits during it do not change what it runs.
# The build's diagnostics go to stderr; its JSON names the test binary.
bin=${SIM_BIN:-$(cargo test --release --features test-support --lib --no-run --message-format=json \
  | sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' | tail -1)}
if [ -z "$bin" ]; then
  echo "run-seeds.sh: the build produced no test binary" >&2
  exit 2
fi
echo "binary $bin layout ${SIM_LAYOUT:-linear} mode $mode seeds $first..$((first + count))" >&2
per=$(( (count + jobs - 1) / jobs ))
out=$(mktemp -d)
for j in $(seq 0 $((jobs - 1))); do
  from=$((first + j * per))
  n=$per
  if [ $((from + n)) -gt $((first + count)) ]; then n=$((first + count - from)); fi
  [ "$n" -gt 0 ] || continue
  SIM_MODE=$mode SIM_SEEDS_FROM=$from SIM_SEEDS=$n \
    "$bin" archive::v6::sim::tests::seeds_from_env --ignored --nocapture >"$out/$j.log" 2>&1 &
done
wait || true
cat "$out"/*.log | grep -E '^seed |^violation' || true
lines=$(cat "$out"/*.log | grep -cE '^seed [0-9]+ (ok|FAILED)' || true)
if grep -q 'FAILED' "$out"/*.log; then
  echo "failures:"; grep -h 'FAILED' "$out"/*.log
  exit 1
fi
if [ "$lines" -ne "$count" ]; then
  echo "run-seeds.sh: $lines seed lines for $count seeds; logs in $out" >&2
  exit 3
fi
