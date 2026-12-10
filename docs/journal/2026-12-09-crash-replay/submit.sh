#!/bin/bash
# Submit the crash replay for one commit to SystemsLab:
#   submit.sh <commit> [label]
# Run from anywhere inside a dendro checkout that holds this directory and
# the commit. Packs `git archive <commit>` with this directory (as committed
# at HEAD) copied in, uploads it to the context $CR_CONTEXT (or a new
# context described by context.md), and submits crash-replay.toml, one job
# per filesystem. Prints the experiment id. Environment: CR_WORKLOADS,
# CR_TICKS, CR_SAMPLE override the spec's defaults. CR_PATCH names a patch
# (relative to this directory, e.g. control-nosync.patch) applied to the
# copied tree with `git apply`; it is for a control build of dendro.
set -eu
SL=https://iop-aws.systemslab.iop.systems
COMMIT=$(git rev-parse --verify "$1^{commit}")
SUFFIX=${CR_PATCH:+-${CR_PATCH%.patch}}
LABEL=${2:-$(git rev-parse --short=12 "$COMMIT")$SUFFIX}
TOP=$(git rev-parse --show-toplevel)
REL=docs/journal/2026-12-09-crash-replay
HARNESS=$(git rev-parse HEAD)
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
mkdir "$T/src"
git -C "$TOP" archive "$COMMIT" | tar -x -C "$T/src"
rm -rf "$T/src/$REL"
mkdir -p "$T/src/$REL"
git -C "$TOP" archive "$HARNESS" "$REL" | tar -x -C "$T/src"
echo "$COMMIT" > "$T/src/DENDRO_COMMIT"
echo "$HARNESS" > "$T/src/HARNESS_COMMIT"
if [ -n "${CR_PATCH:-}" ]; then
  git -C "$T/src" apply "$T/src/$REL/$CR_PATCH"
  echo "$CR_PATCH" > "$T/src/DENDRO_PATCH"
fi
NAME="cr-src-$(git rev-parse --short=12 "$COMMIT")$SUFFIX-$(git rev-parse --short=8 "$HARNESS")-$(date -u +%Y%m%d%H%M%S).tgz"
tar -czf "$T/$NAME" -C "$T/src" .
CTX=${CR_CONTEXT:-}
if [ -z "$CTX" ]; then
  CTX=$(systemslab --systemslab-url "$SL" context new --name dendro-crash-replay \
        --description-file "$TOP/$REL/context.md" --output-format short)
  echo "context $CTX" >&2
fi
systemslab --systemslab-url "$SL" artifact upload "$T/$NAME" --context "$CTX" >&2
P=(-p "SRC=$NAME" -p "LABEL=$LABEL")
[ -n "${CR_WORKLOADS:-}" ] && P+=(-p "WORKLOADS=$CR_WORKLOADS")
[ -n "${CR_TICKS:-}" ] && P+=(-p "TICKS=$CR_TICKS")
[ -n "${CR_SAMPLE:-}" ] && P+=(-p "SAMPLE=$CR_SAMPLE")
systemslab --systemslab-url "$SL" submit "$TOP/$REL/crash-replay.toml" --context "$CTX" "${P[@]}"
