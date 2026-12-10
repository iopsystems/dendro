#!/usr/bin/env bash
# Run simulation seeds in parallel: run-seeds.sh <mode> <first> <count> [jobs]
# <mode> is adversarial, ext4 or xfs. Prints one line per seed; a failing
# seed prints its violations. Exits non-zero when any seed failed.
set -euo pipefail
mode=$1 first=$2 count=$3 jobs=${4:-8}
cd "$(git rev-parse --show-toplevel)"
bin=$(cargo test --release --features test-support --lib --no-run --message-format=json 2>/dev/null \
  | sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' | tail -1)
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
if grep -q 'FAILED' "$out"/*.log; then
  echo "failures:"; grep -h 'FAILED' "$out"/*.log
  exit 1
fi
