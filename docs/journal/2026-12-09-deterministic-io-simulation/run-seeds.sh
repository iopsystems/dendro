#!/usr/bin/env bash
# Run simulation seeds in parallel: run-seeds.sh <mode> <first> <count> [jobs]
# <mode> is adversarial, ext4 or xfs. Prints one line per seed, ending in
# the layout it ran (SIM_LAYOUT, linear by default); a failing seed prints
# its violations. Exits with cargo's status when the build fails, and 2
# when the build names no test binary. Otherwise exits 3 when the seed
# lines tagged with the layout asked for are not one per seed (a binary
# that cannot run, or a stale one that does not run the seeds or ignores
# SIM_LAYOUT), whether or not a seed failed; otherwise 1 when any seed
# failed or any process exited non-zero.
#
# Each process writes stderr, which carries the seed and violation lines,
# to <j>.log, and stdout, which carries the test harness's own lines, to
# <j>.out: the harness's "has been running for over 60 seconds" goes to
# stdout and, in one file with stderr, could land inside a seed line and
# hide its layout tag. A process that exits non-zero has its <j>.out
# printed after the seed lines.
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
pids=()
for j in $(seq 0 $((jobs - 1))); do
  from=$((first + j * per))
  n=$per
  if [ $((from + n)) -gt $((first + count)) ]; then n=$((first + count - from)); fi
  [ "$n" -gt 0 ] || continue
  SIM_MODE=$mode SIM_SEEDS_FROM=$from SIM_SEEDS=$n \
    "$bin" archive::v6::sim::tests::seeds_from_env --ignored --nocapture \
    >"$out/$j.out" 2>"$out/$j.log" &
  pids+=("$!:$j")
done
exited=()
for p in ${pids[@]+"${pids[@]}"}; do
  status=0
  wait "${p%%:*}" || status=$?
  if [ "$status" -ne 0 ]; then exited+=("${p#*:}:$status"); fi
done
cat "$out"/*.log | grep -E '^seed |^violation' || true
for e in ${exited[@]+"${exited[@]}"}; do
  echo "process ${e%%:*} exited ${e#*:}; stderr in $out/${e%%:*}.log; its stdout:"
  cat "$out/${e%%:*}.out"
done
# Only seed lines that end in the layout asked for count: a binary that
# ignores SIM_LAYOUT prints untagged lines, or lines with the other tag.
want=${SIM_LAYOUT:-linear}
lines=$(cat "$out"/*.log | grep -cE "^seed [0-9]+ (ok|FAILED) .*layout=${want}:?\$" || true)
failed=0
# A process can fail after its last seed line (libtest's verdict is on stdout).
if [ "${#exited[@]}" -gt 0 ]; then failed=1; fi
if grep -q 'FAILED' "$out"/*.log; then
  echo "failures:"; grep -h 'FAILED' "$out"/*.log
  failed=1
fi
if [ "$lines" -ne "$count" ]; then
  echo "run-seeds.sh: $lines seed lines tagged layout=$want for $count seeds; logs in $out" >&2
  exit 3
fi
exit $failed
