#!/bin/bash
# Put the two patched dendro trees where the bench and the rezolus builds
# expect them.
#   prepare.sh <dendro checkout or extracted tarball of this tree> <v5 source>
# <v5 source> is a git repository holding 3dc5c1b (a clone of dendro, or the
# local checkout). Writes bench/build/{v5,v6} (versions as in their trees,
# for the bench) and bench/build/{v5,v6}-rel (versions 0.8.4 and 0.8.99, so
# `[patch.crates-io]` takes them in place of rezolus's dendro ^0.8.3).
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
root=$1
v5src=$2
out=$here/bench/build
rm -rf "$out"
mkdir -p "$out/v5" "$out/v6"
git -C "$v5src" archive 3dc5c1b | tar -x -C "$out/v5"
(cd "$root" && tar -cf - --exclude=./docs --exclude=./target --exclude=./.git --exclude=./tools .) | tar -x -C "$out/v6"
patch -s -p1 -d "$out/v5" < "$here/v5.patch"
patch -s -p1 -d "$out/v6" < "$here/v6.patch"
cp -R "$out/v5" "$out/v5-rel"
cp -R "$out/v6" "$out/v6-rel"
sed -i.bak 's/^version = "0.8.4-alpha.0"$/version = "0.8.4"/' "$out/v5-rel/Cargo.toml"
sed -i.bak 's/^version = "0.9.0-alpha.1"$/version = "0.8.99"/' "$out/v6-rel/Cargo.toml"
grep -m1 '^version' "$out/v5-rel/Cargo.toml" | grep -q '0.8.4"'
grep -m1 '^version' "$out/v6-rel/Cargo.toml" | grep -q '0.8.99"'
echo "prepared $out"
