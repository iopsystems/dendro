#!/bin/bash
# Build the binaries for the hindsight v5/v6 comparison.
#   build.sh <dendro git clone> <rezolus checkout at 34b1e426> <out dir>
# Writes to <out dir>: rezolus-v5 (dendro 3dc5c1b + gate2/v5.patch, as Gate 2's
# I3), rezolus-v6main (fdbf0fc, main before the time-ordered copy),
# rezolus-v6carry (e9281db, the carry change as reviewed, before main was
# merged into it for pull request #143; #143 is squash-merged, so e9281db is
# never on main and is fetched from refs/pull/143/head), rezolus-v6cc
# (f441cb4, main with the time-ordered copy, merged with e9281db; the merge
# is made here and its tree must be 2aaa0c68), each v6 tree with
# v6-head.patch;
# gate2bench (v5 and v6cc), gate2query-v5 and gate2query-v6 (query/, against
# the v5 and v6cc trees), eofmap (eofmap.c) and loadgen.
# The rerun of 2026-12-15 replaced the first run's v6 arms (b5f87cd and
# 67cd656); its builds are in git history.
# deps-<arm>.txt lists every crate each rezolus links, to show what besides
# dendro differs between the builds.
# v6-head.patch is gate2/v6.patch carried to the current tree, without the
# three diagnostic switches nothing here sets, plus a per-kind count of the
# records each process appends, written on the space-stats line.
# H_METRIKEN_STORAGE=<version>, when set, pins metriken-storage to that
# release in every rezolus build (2026-12-28: 0.15.3, the writer that forgets
# retention-dropped long-table occupants); metriken-storage-<arm>.txt names
# the version each build locked.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
g2=$here/../2026-11-18-single-file-log-container/gate2
dg=$1 rz=$2 out=$3
w=$(mktemp -d)
mkdir -p "$out"
setver() { # <tree> <from> <to>
  sed -i.bak "s/^version = \"$2\"\$/version = \"$3\"/" "$1/Cargo.toml"
  grep -q "^version = \"$3\"\$" "$1/Cargo.toml"
}
mkdir -p "$w/v5"
git -C "$dg" archive 3dc5c1b | tar -x -C "$w/v5"
patch -s -p1 -d "$w/v5" < "$g2/v5.patch"
setver "$w/v5" 0.8.4-alpha.0 0.8.4
# v6cc: f441cb4 merged with e9281db. The one conflict is the journal index's
# rows; both are kept, f441cb4's first.
CC_TREE=2aaa0c68e448d1ba88966635cdbf35c4c1b0409f
# e9281db is an ancestor of refs/pull/143/head (#143's head before its squash
# merge), and never on main.
CARRY=e9281db31fc8127329d26182697b7048dcda4d0c
git -C "$dg" cat-file -e "$CARRY^{commit}" 2>/dev/null \
  || git -C "$dg" fetch -q origin refs/pull/143/head
git -C "$dg" cat-file -e "$CARRY^{commit}"
m=$(mktemp -d)
git -C "$dg" worktree add -q --detach "$m" f441cb4
git -C "$m" -c user.name=build -c user.email=build@invalid merge -q --no-commit e9281db >/dev/null 2>&1 || true
sed -i '/^<<<<<<< /d; /^=======$/d; /^>>>>>>> /d' "$m/docs/journal/README.md"
git -C "$m" add -A
tree=$(git -C "$m" write-tree)
[ "$tree" = "$CC_TREE" ] || { echo "v6cc tree $tree, expected $CC_TREE"; exit 1; }
echo "v6cc tree $tree (f441cb4 + e9281db)" >> "$out/COMMITS"
for c in main:fdbf0fc carry:e9281db cc:$CC_TREE; do
  n=${c%%:*} sha=${c#*:}
  mkdir -p "$w/v6$n"
  git -C "$dg" archive "$sha" | tar -x -C "$w/v6$n"
  patch -s -p1 -d "$w/v6$n" < "$here/v6-head.patch"
  setver "$w/v6$n" 0.9.0-alpha.2 0.8.99
  echo "v6$n $sha" >> "$out/COMMITS"
done
git -C "$dg" worktree remove --force "$m"
echo "v5 3dc5c1b" >> "$out/COMMITS"
cp -R "$g2/bench" "$w/bench"
rm -rf "$w/bench/build"
mkdir -p "$w/bench/build"
cp -R "$w/v5" "$w/bench/build/v5"
cp -R "$w/v6cc" "$w/bench/build/v6"
(cd "$w/bench" && cargo build --release -q)
install -m 0755 "${CARGO_TARGET_DIR:-$w/bench/target}/release/gate2bench" "$out/"
rm -rf "$rz/crates/gate2query"
cp -R "$here/query" "$rz/crates/gate2query"
sed -i.bak 's#^members = \[#members = ["crates/gate2query", #' "$rz/Cargo.toml"
grep -q 'crates/gate2query' "$rz/Cargo.toml"
for v in v5 v6main v6carry v6cc; do
  cp "$rz/Cargo.toml" "$rz/Cargo.toml.hbak"
  printf '\n[patch.crates-io]\ndendro = { path = "%s" }\n' "$w/$v" >> "$rz/Cargo.toml"
  # rezolus on its own, so gate2query's features cannot reach it.
  (cd "$rz" && cargo update -q -p dendro)
  # H_METRIKEN_STORAGE set: every rezolus build and gate2query take that
  # metriken-storage release (cargo update --precise).
  if [ -n "${H_METRIKEN_STORAGE:-}" ]; then
    (cd "$rz" && cargo update -q -p metriken-storage --precise "$H_METRIKEN_STORAGE")
  fi
  (cd "$rz" && cargo build -q --release -p rezolus)
  install -m 0755 "${CARGO_TARGET_DIR:-$rz/target}/release/rezolus" "$out/rezolus-$v"
  case $v in v5) q=gate2query-v5;; v6cc) q=gate2query-v6;; *) q=;; esac
  if [ -n "$q" ]; then
    (cd "$rz" && cargo build -q --release -p gate2query)
    install -m 0755 "${CARGO_TARGET_DIR:-$rz/target}/release/gate2query" "$out/$q"
  fi
  (cd "$rz" && cargo tree -q -i dendro --depth 0 | head -1) | tee "$out/dendro-$v.txt"
  # The metriken-storage the build locked, from Cargo.lock as it built.
  awk '/^name = "metriken-storage"$/ {getline; print "metriken-storage " $3}' "$rz/Cargo.lock" | tr -d '"' | tee "$out/metriken-storage-$v.txt"
  (cd "$rz" && cargo tree -q -p rezolus -e normal --prefix none | sed 's/ (\*)$//; s/ (proc-macro)$//' | sort -u) > "$out/deps-$v.txt"
  mv "$rz/Cargo.toml.hbak" "$rz/Cargo.toml"
  git -C "$rz" checkout -q Cargo.lock 2>/dev/null || true
done
cc -O2 -Wall -o "$out/eofmap" "$here/eofmap.c"
echo "built $(ls "$out" | tr '\n' ' ')"
