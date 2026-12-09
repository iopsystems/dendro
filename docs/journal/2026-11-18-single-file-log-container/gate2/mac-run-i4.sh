#!/bin/bash
# Gate 2's I4 criteria on APFS (macOS), warm only (cold needs `sudo purge`;
# pass COLD=purge when run as root).
#   mac-run-i4.sh <bin dir> <input tar.zst holding src.dendro> <work dir> <set>
set -u
BIN=$1 INPUT=$2 W=$3 SET=$4
COLDS="none ${COLD:-}"
rm -rf "$W"; mkdir -p "$W"
zstd -q -dc "$INPUT" | tar -xf - -C "$W"
for k in 1 2 3; do cp "$W/src.dendro" "$W/v5a$k.dendro"; for s in -wal -shm; do [ -e "$W/src.dendro$s" ] && cp "$W/src.dendro$s" "$W/v5a$k.dendro$s"; done; done
"$BIN/gate2bench" copyforward --src "$W/src.dendro" --dst "$W/v6c.dendro"
sync
rm -f "$W"/src.dendro*
ls -ls "$W"
A="v5a1=$W/v5a1.dendro v5a2=$W/v5a2.dendro v5a3=$W/v5a3.dendro v6c=$W/v6c.dendro"
echo "RESULT crit=host mode=i4 fs=apfs set=$SET blksz=$(stat -f %k "$W/v6c.dendro")"
"$BIN/gate2bench" fingerprint v5a1=$W/v5a1.dendro v6c=$W/v6c.dendro
cp "$W/v5a1.dendro" "$W/inplace.dendro"
"$BIN/gate2bench" inplace --path "$W/inplace.dendro"
"$BIN/gate2bench" fingerprint v5a1=$W/v5a1.dendro v6i=$W/inplace.dendro
rm -f "$W"/inplace.dendro*
"$BIN/gate2query-v5" answers "$W/v5a1.dendro" > "$W/answers-v5.txt"
"$BIN/gate2query-v6" answers "$W/v6c.dendro" > "$W/answers-v6.txt"
echo "RESULT crit=answers queries=$(wc -l < "$W/answers-v5.txt") equal=$(cmp -s "$W/answers-v5.txt" "$W/answers-v6.txt" && echo true || echo false)"
"$BIN/gate2bench" stat $A | sed 's/crit=space/crit=S1/'
for c in $COLDS; do
  "$BIN/gate2bench" open --trials 15 --cold $c --set "$SET" $A
  "$BIN/gate2bench" scan --trials 15 --cold $c --set "$SET" $A
  "$BIN/gate2bench" fetch --trials 15 --cold $c --set "$SET" $A
  "$BIN/gate2bench" convert --trials 15 --cold $c --src "$W/v5a1.dendro" --tmp "$W"
done
ARMS=(v5a1 v5a2 v5a3 v6c)
for t in $(seq 0 14); do
  for k in 0 1 2 3; do
    arm=${ARMS[$(( (t + k) % 4 ))]}
    case $arm in v5*) q="$BIN/gate2query-v5";; *) q="$BIN/gate2query-v6";; esac
    cat "$W/$arm.dendro" > /dev/null
    "$q" run "$W/$arm.dendro" $arm "$SET" $t $k
  done
done
echo "$(date -u +%FT%TZ) done"
