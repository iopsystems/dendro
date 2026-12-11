#!/bin/bash
# Build the binaries for the hindsight v5/v6 comparison.
#   build.sh <dendro git clone> <rezolus checkout at 34b1e426> <out dir>
# Writes to <out dir>: rezolus-v5 (dendro 3dc5c1b + gate2/v5.patch, as Gate 2's
# I3), rezolus-v6main (b5f87cd + v6-head.patch), rezolus-v6fix (67cd656 +
# v6-head.patch), gate2bench (v5 and v6fix), gate2query-v5 and
# gate2query-v6 (query/, against the v5 and v6fix trees), and loadgen.
# deps-<arm>.txt lists every crate each rezolus links, to show what besides
# dendro differs between the builds.
# v6-head.patch is gate2/v6.patch carried to the current tree, without the
# three diagnostic switches nothing here sets, plus a per-kind count of the
# records each process appends, written on the space-stats line.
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
for c in main:b5f87cd fix:67cd656; do
  n=${c%%:*} sha=${c#*:}
  mkdir -p "$w/v6$n"
  git -C "$dg" archive "$sha" | tar -x -C "$w/v6$n"
  patch -s -p1 -d "$w/v6$n" < "$here/v6-head.patch"
  setver "$w/v6$n" 0.9.0-alpha.2 0.8.99
  echo "v6$n $sha" >> "$out/COMMITS"
done
echo "v5 3dc5c1b" >> "$out/COMMITS"
cp -R "$g2/bench" "$w/bench"
rm -rf "$w/bench/build"
mkdir -p "$w/bench/build"
cp -R "$w/v5" "$w/bench/build/v5"
cp -R "$w/v6fix" "$w/bench/build/v6"
(cd "$w/bench" && cargo build --release -q)
install -m 0755 "${CARGO_TARGET_DIR:-$w/bench/target}/release/gate2bench" "$out/"
rm -rf "$rz/crates/gate2query"
cp -R "$here/query" "$rz/crates/gate2query"
sed -i.bak 's#^members = \[#members = ["crates/gate2query", #' "$rz/Cargo.toml"
grep -q 'crates/gate2query' "$rz/Cargo.toml"
for v in v5 v6main v6fix; do
  cp "$rz/Cargo.toml" "$rz/Cargo.toml.hbak"
  printf '\n[patch.crates-io]\ndendro = { path = "%s" }\n' "$w/$v" >> "$rz/Cargo.toml"
  # rezolus on its own, so gate2query's features cannot reach it.
  (cd "$rz" && cargo update -q -p dendro && cargo build -q --release -p rezolus)
  install -m 0755 "${CARGO_TARGET_DIR:-$rz/target}/release/rezolus" "$out/rezolus-$v"
  case $v in v5) q=gate2query-v5;; v6fix) q=gate2query-v6;; *) q=;; esac
  if [ -n "$q" ]; then
    (cd "$rz" && cargo build -q --release -p gate2query)
    install -m 0755 "${CARGO_TARGET_DIR:-$rz/target}/release/gate2query" "$out/$q"
  fi
  (cd "$rz" && cargo tree -q -i dendro --depth 0 | head -1) | tee "$out/dendro-$v.txt"
  (cd "$rz" && cargo tree -q -p rezolus -e normal --prefix none | sed 's/ (\*)$//; s/ (proc-macro)$//' | sort -u) > "$out/deps-$v.txt"
  mv "$rz/Cargo.toml.hbak" "$rz/Cargo.toml"
  git -C "$rz" checkout -q Cargo.lock 2>/dev/null || true
done
echo "built $(ls "$out" | tr '\n' ' ')"
