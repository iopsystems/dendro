#!/usr/bin/env bash
#
# Run the v6 fuzz targets in fuzz/ for a bounded time each.
#
#     scripts/fuzz.sh [SECONDS] [TARGET...]
#
# SECONDS defaults to 60; the targets default to all five byte and mutation
# targets (`sim` runs only when named; it is built with `--features sim`). Each target
# starts from its committed seeds (fuzz/seeds/) and writes what it finds
# to fuzz/corpus/TARGET, which git ignores. A crash, an allocation over
# 256 MiB, RSS over 2 GiB or one input running over 10 s stops the run and
# leaves the input in fuzz/artifacts/TARGET/.
#
# Needs a nightly toolchain and cargo-fuzz (`cargo install cargo-fuzz`).
# FUZZ_TOOLCHAIN overrides the toolchain, `+nightly` by default.

set -euo pipefail

cd "$(dirname "$0")/../fuzz"
secs=${1:-60}
shift || true
targets=("$@")
if [ ${#targets[@]} -eq 0 ]; then
    targets=(open_bytes open_path verify mutate writer_open)
fi
toolchain=${FUZZ_TOOLCHAIN:-+nightly}

for t in "${targets[@]}"; do
    extra=()
    case $t in
        mutate | writer_open)
            seeds=(seeds/mutate)
            max_len=256
            ;;
        sim)
            seeds=()
            max_len=4096
            extra=(--features sim)
            ;;
        *)
            seeds=(seeds/files seeds/regions ../tests/fixtures)
            max_len=16384
            ;;
    esac
    mkdir -p "corpus/$t" "artifacts/$t"
    echo "== $t, ${secs}s"
    # shellcheck disable=SC2086
    cargo $toolchain fuzz run ${extra[@]+"${extra[@]}"} "$t" "corpus/$t" ${seeds[@]+"${seeds[@]}"} -- \
        -max_total_time="$secs" -max_len="$max_len" \
        -rss_limit_mb=2048 -malloc_limit_mb=256 -timeout=10 \
        -artifact_prefix="artifacts/$t/" -print_final_stats=1
done
