#!/bin/bash
# The body of a crash-replay.toml job: build, then run.sh. Runs as root on a
# SystemsLab host with the source unpacked at /tmp/job/src and $FS set.
#   job.sh <xfstests commit> <workloads> <ticks> <sample>
set -u
XFSTESTS=$1 WORKLOADS=$2 TICKS=$3 SAMPLE=$4
OUT=/tmp/job/out BIN=/tmp/job/bin SRC=/tmp/job/src
H=$SRC/docs/journal/2026-12-09-crash-replay
for i in 1 2 3 4 5 6; do
  command -v cc >/dev/null && command -v mkfs.xfs >/dev/null && command -v git >/dev/null && command -v dmsetup >/dev/null && break
  apt-get update -qq >/dev/null 2>&1
  apt-get install -y -qq git build-essential pkg-config curl xfsprogs e2fsprogs dmsetup >/dev/null 2>&1 || sleep 20
done
# The hosts run Debian 13, whose cloud kernel ships dm-log-writes. On an
# Ubuntu cloud kernel it is in linux-modules-extra.
modprobe dm-log-writes 2>/dev/null || apt-get install -y -qq "linux-modules-extra-$(uname -r)" >/dev/null 2>&1
curl -sSf https://sh.rustup.rs | sh -s -- -y -q --profile minimal >/dev/null 2>&1
export PATH="$HOME/.cargo/bin:$PATH"
rustc --version
{ echo "dendro $(cat $SRC/DENDRO_COMMIT)"; [ -f $SRC/DENDRO_PATCH ] && echo "patch $(cat $SRC/DENDRO_PATCH)"; echo "harness $(cat $SRC/HARNESS_COMMIT)"; echo "xfstests $XFSTESTS"; rustc --version; } | tee $OUT/commit.txt

git clone -q https://git.kernel.org/pub/scm/fs/xfs/xfstests-dev.git /tmp/job/xfstests \
  && git -C /tmp/job/xfstests checkout -q "$XFSTESTS" || { echo "XFSTESTS CLONE FAILED"; exit 0; }
L=/tmp/job/xfstests/src/log-writes
cc -O2 -o $BIN/replay-log $L/replay-log.c $L/log-writes.c || { echo "REPLAY-LOG BUILD FAILED"; exit 0; }

(cd $H/replayprobe && cargo build --release -q 2>&1 | tail -20)
install -m 0755 $H/replayprobe/target/release/replayprobe $BIN/ || { echo "PROBE BUILD FAILED"; exit 0; }
case " $WORKLOADS " in *" convert "*)
  (cd $SRC/tools/old-format-helper && cargo build --release -q 2>&1 | tail -20)
  install -m 0755 $SRC/tools/old-format-helper/target/release/old-format-helper $BIN/ || echo "OLD-FORMAT-HELPER BUILD FAILED"
  ;;
esac
ls -l $BIN

export CR_TICKS=$TICKS CR_SAMPLE=$SAMPLE
bash $H/run.sh "$FS" $BIN $OUT "$WORKLOADS" > $OUT/run.log 2>&1 &
RUN=$!
tail -n +1 -f $OUT/run.log --pid=$RUN | grep --line-buffered -E '^(RESULT|PLAN|POINT|[0-9]{4}-|X |NO |DM |MOUNT|LOG-|V5|WORKLOAD|REPLAY-|SNAPSHOT|UMOUNT|FINGERPRINT|replay exited|FILE |RESUMED|FORMAT)'
wait $RUN
n=0; for w in $WORKLOADS; do grep -q "^RESULT workload=$w fs=$FS " $OUT/run.log && n=$((n+1)); done
echo "workloads with a result: $n of $(echo $WORKLOADS | wc -w)"
[ "$n" = "$(echo $WORKLOADS | wc -w)" ] && grep -q "Z done$" $OUT/run.log && echo 0 > $OUT/status
exit 0
