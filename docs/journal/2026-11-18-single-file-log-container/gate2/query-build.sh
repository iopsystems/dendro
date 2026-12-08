#!/bin/bash
# Build gate2query twice, against dendro v5 and v6, in a rezolus checkout.
#   query-build.sh <rezolus checkout at 34b1e426> <out dir>
# Needs prepare.sh to have run. Installs <out>/gate2query-v5 and -v6.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
rz=$1
out=$2
mkdir -p "$out"
rm -rf "$rz/crates/gate2query"
cp -R "$here/query" "$rz/crates/gate2query"
grep -q 'crates/gate2query' "$rz/Cargo.toml" || sed -i.bak 's#^members = \[#members = ["crates/gate2query", #' "$rz/Cargo.toml"
for v in v5 v6; do
  cp "$rz/Cargo.toml" "$rz/Cargo.toml.g2"
  printf '\n[patch.crates-io]\ndendro = { path = "%s" }\n' "$here/bench/build/$v-rel" >> "$rz/Cargo.toml"
  (cd "$rz" && cargo update -q -p dendro && cargo build -q --release -p gate2query ${G2_REZOLUS:+-p rezolus})
  install -m 0755 "${CARGO_TARGET_DIR:-$rz/target}/release/gate2query" "$out/gate2query-$v"
  if [ -n "${G2_REZOLUS:-}" ]; then install -m 0755 "${CARGO_TARGET_DIR:-$rz/target}/release/rezolus" "$out/rezolus-$v"; fi
  (cd "$rz" && cargo tree -q -i dendro --depth 0 | head -1) | tee "$out/dendro-$v.txt"
  mv "$rz/Cargo.toml.g2" "$rz/Cargo.toml"
done
