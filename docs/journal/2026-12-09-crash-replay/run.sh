#!/bin/bash
# Crash replay on Linux, as root:
#   run.sh <fs> <bin dir> <out dir> [workloads]
# <fs> is ext4 or xfs. <bin dir> holds replayprobe, replay-log and, for the
# convert workload, old-format-helper. Workloads default to
# "control append evict rebase kill convert".
#
# Per workload: a fresh 1 GiB loop device under a dm-log-writes target whose
# log is a second loop device; mkfs (default options) and mount (default
# options) through the target; the workload; umount; then
# `replayprobe replay`, which replays the log to each point onto a third
# loop device and checks a dm snapshot of it (see src/main.rs, `replay`).
# Every image is under /var/tmp (the root EBS volume): /tmp on the
# SystemsLab hosts is a tmpfs.
set -u
FS=$1 BIN=$2 OUT=$3
WORKLOADS=${4:-"control append evict rebase kill convert"}
W=/var/tmp/crash-replay
REC=/mnt/cr-rec CHK=/mnt/cr-chk
mkdir -p "$OUT" "$W" $REC $CHK
log() { echo "$(date -u +%FT%TZ) $*"; }
P="$BIN/replayprobe"
export REPLAY_LOG="$BIN/replay-log"

teardown() {
  umount $REC 2>/dev/null; umount $CHK 2>/dev/null
  dmsetup remove crsnap 2>/dev/null; dmsetup remove crlog 2>/dev/null
  for f in data log replay cow; do
    for d in $(losetup -j "$W/$f.img" -O NAME -n 2>/dev/null); do losetup -d "$d"; done
  done
}

modprobe dm-log-writes || { echo "NO dm-log-writes MODULE"; exit 1; }
modprobe dm-snapshot || { echo "NO dm-snapshot MODULE"; exit 1; }
dmsetup targets | grep -E '^(log-writes|snapshot)' || { echo "DM TARGETS MISSING"; exit 1; }
MKFS_V=$(if [ "$FS" = xfs ]; then mkfs.xfs -V; else mkfs.ext4 -V 2>&1 | head -1; fi)
echo "RESULT crit=host fs=$FS kernel=$(uname -r) host=$(hostname) cpus=$(nproc) mkfs=[$MKFS_V] dmsetup=[$(dmsetup --version | tr '\n' ' ')] os=[$(. /etc/os-release; echo "$PRETTY_NAME")]"

for WL in $WORKLOADS; do
  teardown
  rm -f "$W"/*.img
  rm -rf "$W/ref"
  truncate -s 1G "$W/data.img" "$W/replay.img"
  truncate -s 16G "$W/log.img"
  truncate -s 1G "$W/cow.img"
  DATA=$(losetup -f --show "$W/data.img")
  LOGD=$(losetup -f --show "$W/log.img")
  REP=$(losetup -f --show "$W/replay.img")
  COW=$(losetup -f --show "$W/cow.img")
  SZ=$(blockdev --getsz "$DATA")
  dmsetup create crlog --table "0 $SZ log-writes $DATA $LOGD" || { echo "LOG-WRITES CREATE FAILED"; exit 1; }
  if [ "$FS" = xfs ]; then mkfs.xfs -q -f /dev/mapper/crlog; else mkfs.ext4 -q -F /dev/mapper/crlog; fi
  dmsetup message crlog 0 mark mkfs
  mount /dev/mapper/crlog $REC || { echo "MOUNT FAILED"; exit 1; }
  echo "RESULT crit=mount workload=$WL fs=$FS options=[$(findmnt -n -o OPTIONS $REC)]"
  SIDE="$OUT/side-$WL-$FS.txt"
  : > "$SIDE"
  REF=
  if [ "$WL" = convert ]; then
    # The v5 input, written by dendro 0.8.3 before the `start` mark, and its
    # reference fingerprint, read from a copy off the recorded device.
    "$BIN/old-format-helper" 083 create $REC/a.dendro --streams 4 >> "$SIDE" 2>&1 \
      && "$BIN/old-format-helper" 083 write $REC/a.dendro --ticks 320 --seal-every 50 > /dev/null 2>> "$SIDE" \
      || { echo "V5 INPUT FAILED"; cat "$SIDE"; teardown; continue; }
    mkdir -p "$W/ref" && cp -a $REC/a.dendro* "$W/ref/"
    ls -l $REC | tee -a "$SIDE"
    "$P" fingerprint "$W/ref/a.dendro" > "$OUT/ref-$FS.txt" 2>&1 || { echo "FINGERPRINT FAILED"; cat "$OUT/ref-$FS.txt"; }
    echo "RESULT crit=reference fs=$FS $(cat "$OUT/ref-$FS.txt")"
    REF="$OUT/ref-$FS.txt"
  fi
  sync -f $REC
  dmsetup message crlog 0 mark start
  log "workload $WL on $FS"
  if [ "$WL" = kill ]; then
    REPLAY_DM=crlog "$P" workload kill-a $REC/a.dendro >> "$SIDE" 2>&1
    echo "kill-a exited $?" >> "$SIDE"
    dmsetup message crlog 0 mark K && echo "M K" >> "$SIDE"
    REPLAY_DM=crlog "$P" workload kill-b $REC/a.dendro >> "$SIDE" 2>&1
  else
    REPLAY_DM=crlog "$P" workload "$WL" $REC/a.dendro >> "$SIDE" 2>&1
  fi
  echo "workload exited $?" >> "$SIDE"
  grep -E '^(X |INODE|RESUMED|FORMAT|EVICTED|KILLING|kill-a|workload)' "$SIDE"
  grep -q '^DONE' "$SIDE" || echo "WORKLOAD $WL DID NOT FINISH"
  ls -l $REC
  umount $REC
  dmsetup message crlog 0 mark unmounted
  dmsetup remove crlog
  "$P" entries "$LOGD" | sed "s/^LOG /RESULT crit=log workload=$WL fs=$FS /"
  log "replay $WL on $FS"
  "$P" replay "$WL" "$LOGD" "$REP" "$COW" $CHK "$FS" "$OUT" $REF
  echo "replay exited $?"
  teardown
done
log done
