#!/bin/bash
# Gate 2 on Linux (SystemsLab, c7i.xlarge). One mode per job:
#   linux-run.sh <mode> <fs> <set> <bin dir> <out dir> [input]
# mode:
#   i1     W1, W2: gate2bench tick, 15 trials, arms v5a v5b v5c v6a
#   i1diag W1 diagnosis: 8 trials, the i1 arms and v6 without its sync
#          marker, without preallocation, and without both
#   i2     I2: four `rezolus record` (v5a v5b v5c v6a) for 4 h; S2 samples,
#          R2 opens at 1 h, 2 h, 4 h, W3 stops, S1 on the finished files
#   i3     I3: four `rezolus hindsight` for 4 h; S3 samples; SIGKILL at the end
#   i4src  a 1-hour `rezolus record` with the v5 build, kept as I4's source
#   i4     I4 from [input] (a tar.zst holding src.dendro): the correctness
#          checks, S1, R1, R3, R4, R5, Q1, Q2
#   i1sync W1 diagnosis: O_DSYNC write latency of one tick's size (51,200
#          bytes) appending and overwriting in place, beside 4 trials of
#          v5a and v6a ticks on the same host
#   i1ext  W1 with v6 keeping the file longer than its log (v6a) against
#          v6 as before it did (v6noext), beside the i1 arms; 15 trials
#   s1     S1 again from [input]: the I4 copies and copy-forward, the
#          correctness 1 check, and the space of an in-place conversion
# <bin dir> holds gate2bench, rezolus-v5, rezolus-v6, gate2query-v5,
# gate2query-v6 and loadgen. Every measurement is a RESULT line on stdout.
set -u
MODE=$1 FS=$2 SET=$3 BIN=$4 OUT=$5 INPUT=${6:-}
HOURS=${G2_HOURS:-4}
# Seconds in an "hour" of the schedule: 3600 except in a smoke run.
HS=${G2_HOUR_S:-3600}
MNT=/mnt/t
mkdir -p "$OUT"
log() { echo "$(date -u +%FT%TZ) $*"; }
# Run a command as the OOM killer's first choice. The query binaries can
# exhaust memory on a 4-hour recording (the /cgroups section); without this
# the kernel may kill the SystemsLab agent instead, and the job is lost.
oomfirst() { ( echo 1000 > /proc/self/oom_score_adj; exec "$@" ); }
now_ms() { date +%s%3N; }

setup_fs() {
  # On the root filesystem (EBS): /tmp on these hosts is a tmpfs, which
  # would put the filesystem under test in memory.
  IMG=/var/tmp/gate2-fs.img
  rm -f $IMG
  truncate -s 24G $IMG
  echo "RESULT crit=image path=$IMG backing=$(findmnt -n -o SOURCE,FSTYPE -T $IMG | tr -s " " :) avail=$(df --output=avail -B1 /var/tmp | tail -1)"
  case "$(findmnt -n -o FSTYPE -T $IMG)" in tmpfs|ramfs) echo "IMAGE ON TMPFS"; exit 1;; esac
  LOOP=$(losetup --direct-io=on -f --show $IMG)
  if [ "$FS" = xfs ]; then mkfs.xfs -q -f "$LOOP"; else mkfs.ext4 -q -F "$LOOP"; fi
  mkdir -p $MNT
  mount -o discard "$LOOP" $MNT || { echo "MOUNT FAILED"; exit 1; }
  mount | grep $MNT
  echo "RESULT crit=host mode=$MODE fs=$FS set=$SET kernel=$(uname -r) host=$(hostname) cpus=$(nproc) mem_kb=$(awk '/MemTotal/ {print $2}' /proc/meminfo) blksz=$(stat -f -c %S $MNT)"
}

start_agent() {
  systemctl stop rezolus >/dev/null 2>&1 || true
  printf '[samplers.cpu_usage]\ntask_attribution = true\n' > /tmp/job/agent.toml
  "$BIN/rezolus-v6" /tmp/job/agent.toml > "$OUT/agent.log" 2>&1 &
  AGENT=$!
  for i in $(seq 1 120); do curl -sf http://127.0.0.1:4241/ >/dev/null && break; sleep 1; done
  curl -sf http://127.0.0.1:4241/ >/dev/null || { echo "AGENT NOT UP"; tail -20 "$OUT/agent.log"; exit 1; }
  log "agent up pid $AGENT"
}

# Thread and cgroup churn for per-task series: 100 threads/s of 5 ms each
# and 5 jobs/s of 50 ms, about 0.75 of the 4 vCPUs.
start_loadgen() {
  "$BIN/loadgen" "$1" 5 100 5 50 > "$OUT/loadgen.log" 2>&1 &
  LOADGEN=$!
}

arm_bin() { case $1 in v5*) echo "$BIN/rezolus-v5";; *) echo "$BIN/rezolus-v6";; esac; }

# Allocated bytes of every arm, when v6a writes a space-stats line.
# $1: the file to watch; the rest: name=path pairs for `stat`.
sampler() {
  local watch=$1; shift
  local last=0 n
  while true; do
    local w
    w=$(ls $watch 2>/dev/null | head -1)
    if [ -n "$w" ]; then
      n=$(wc -l < "$w")
      if [ "$n" -gt "$last" ]; then
        last=$n
        local t; t=$(now_ms)
        local arms=()
        for a in "$@"; do arms+=("${a%%=*}=$(ls ${a#*=} 2>/dev/null | head -1)"); done
        "$BIN/gate2bench" stat "${arms[@]}" | sed "s/^RESULT /RESULT sample=$n wall_ms=$t /"
        "$BIN/gate2bench" live "${arms[-1]}" | sed "s/^RESULT /RESULT sample=$n wall_ms=$t /"
        echo "RESULT crit=stats sample=$n line=$(tail -1 "$w" | tr -d ' ')"
      fi
    fi
    sleep 2
  done
}

sleep_until() { local d=$(( $1 - $(date +%s) )); [ "$d" -gt 0 ] && sleep "$d"; }

case $MODE in
i1)
  setup_fs
  "$BIN/gate2bench" tick --dir $MNT --trials "${G2_TRIALS:-15}" --set "$SET" --arms v5a,v5b,v5c,v6a
  ;;
i1ext)
  setup_fs
  "$BIN/gate2bench" tick --dir $MNT --trials "${G2_TRIALS:-15}" --set "$SET" --arms v5a,v5b,v5c,v6a,v6noext
  ;;
i1diag)
  # W1 diagnosis, not a gate run: v6 without its sync marker, without
  # preallocation, and without both, beside the gate's arms.
  setup_fs
  "$BIN/gate2bench" tick --dir $MNT --trials 8 --set "$SET" --arms v5a,v5b,v5c,v6a,v6nomark,v6noprealloc,v6nomarknoprealloc
  ;;
i2)
  setup_fs
  start_agent
  start_loadgen $(( HOURS * HS + 1200 ))
  declare -A PID
  for arm in v5a v5b v5c v6a; do
    DENDRO_SPACE_STATS=1 "$(arm_bin $arm)" record --url http://127.0.0.1:4241 -o $MNT/$arm.dendro -i 1s > "$OUT/rec-$arm.log" 2>&1 &
    PID[$arm]=$!
  done
  T0=$(date +%s)
  log "recorders started at $T0: ${PID[*]}"
  sampler "$MNT/v6a.dendro.space-stats" v5a=$MNT/v5a.dendro v5b=$MNT/v5b.dendro v5c=$MNT/v5c.dendro v6a=$MNT/v6a.dendro &
  SAMPLER=$!
  for h in $(seq 1 "$HOURS"); do
    if [ "$h" = 1 ] || [ "$h" = 2 ] || [ "$h" = "$HOURS" ]; then
      sleep_until $(( T0 + h * HS - 60 ))
      log "R2 opens at ${h}h"
      "$BIN/gate2bench" opens --n 15 --spread-s 120 --point ${h}h --seed $(( SET * 10 + h )) \
        v5a=$MNT/v5a.dendro v5b=$MNT/v5b.dendro v5c=$MNT/v5c.dendro v6a=$MNT/v6a.dendro
    fi
  done
  sleep_until $(( T0 + HOURS * HS + 90 ))
  for arm in v5a v5b v5c v6a; do kill -0 ${PID[$arm]} 2>/dev/null || echo "RESULT crit=early_exit arm=$arm"; done
  # W3: stop one at a time, 2 minutes apart, the order rotated by set.
  ARMS=(v5a v5b v5c v6a)
  for k in 0 1 2 3; do
    arm=${ARMS[$(( (k + SET - 1) % 4 ))]}
    t=$(now_ms)
    echo "$arm $t" >> "$OUT/sigterm.log"
    kill -TERM ${PID[$arm]}
    wait ${PID[$arm]}; rc=$?
    echo "RESULT crit=W3sig arm=$arm sigterm_ms=$t exit=$rc waited_ms=$(( $(now_ms) - t ))"
    [ "$k" -lt 3 ] && sleep 120
  done
  kill $SAMPLER $LOADGEN $AGENT 2>/dev/null
  for arm in v5a v5b v5c v6a; do
    cp $MNT/$arm.dendro.space-stats "$OUT/" 2>/dev/null
    echo "RESULT crit=W3close arm=$arm line=$(grep -h close $MNT/$arm.dendro.space-stats | tail -1 | tr -d ' ')"
  done
  ls -ls $MNT
  "$BIN/gate2bench" live v5a=$MNT/v5a.dendro v5b=$MNT/v5b.dendro v5c=$MNT/v5c.dendro v6a=$MNT/v6a.dendro | sed 's/crit=live/crit=S1live/'
  # Reported, not gated: R1 and R3 on the finished I2 files, warm.
  "$BIN/gate2bench" open --trials 5 --set i2 v5a=$MNT/v5a.dendro v5b=$MNT/v5b.dendro v5c=$MNT/v5c.dendro v6a=$MNT/v6a.dendro
  "$BIN/gate2bench" scan --trials 3 --set i2 v5a=$MNT/v5a.dendro v5b=$MNT/v5b.dendro v5c=$MNT/v5c.dendro v6a=$MNT/v6a.dendro
  ;;
i3)
  setup_fs
  start_agent
  start_loadgen $(( HOURS * HS + 1200 ))
  declare -A PID
  for arm in v5a v5b v5c v6a; do
    mkdir -p $MNT/$arm
    printf '[general]\nbuffer_dir = "%s"\noutput = "%s"\n' $MNT/$arm $MNT/$arm.snapshot.dendro > /tmp/job/hs-$arm.toml
    DENDRO_SPACE_STATS=1 "$(arm_bin $arm)" hindsight /tmp/job/hs-$arm.toml > "$OUT/hs-$arm.log" 2>&1 &
    PID[$arm]=$!
  done
  T0=$(date +%s)
  log "hindsight started at $T0: ${PID[*]}"
  sampler "$MNT/v6a/.tmp*/hindsight.dendro.space-stats" v5a="$MNT/v5a/.tmp*/hindsight.dendro" v5b="$MNT/v5b/.tmp*/hindsight.dendro" v5c="$MNT/v5c/.tmp*/hindsight.dendro" v6a="$MNT/v6a/.tmp*/hindsight.dendro" &
  SAMPLER=$!
  while [ $(date +%s) -lt $(( T0 + HOURS * HS + 120 )) ]; do
    for arm in v5a v5b v5c v6a; do
      if [ -n "${PID[$arm]}" ] && ! kill -0 ${PID[$arm]} 2>/dev/null; then
        wait ${PID[$arm]}; rc=$?
        echo "RESULT crit=early_exit arm=$arm exit=$rc at_s=$(( $(date +%s) - T0 ))"
        tail -5 "$OUT/hs-$arm.log"
        PID[$arm]=""
      fi
    done
    sleep 10
  done
  for arm in v5a v5b v5c v6a; do [ -n "${PID[$arm]}" ] && kill -KILL ${PID[$arm]}; done
  sleep 2
  kill $SAMPLER $LOADGEN $AGENT 2>/dev/null
  cp $MNT/v6a/.tmp*/hindsight.dendro.space-stats "$OUT/" 2>/dev/null
  ls -lsaR $MNT | head -60
  ;;
i4src)
  setup_fs
  start_agent
  start_loadgen $(( HOURS * HS + 600 ))
  "$BIN/rezolus-v5" record --url http://127.0.0.1:4241 -o $MNT/src.dendro -i 1s -d $(( HOURS * HS ))s > "$OUT/rec-src.log" 2>&1
  echo "RESULT crit=i4src exit=$?"
  kill $LOADGEN $AGENT 2>/dev/null
  ls -ls $MNT
  (cd $MNT && tar -cf - src.dendro* | zstd -q -T0 -o /tmp/job/i4src.tar.zst)
  ls -l /tmp/job/i4src.tar.zst
  ;;
i1sync)
  setup_fs
  dsync() { # $1 label, then dd arguments; 600 writes of 51,200 bytes, each synced
    local l=$1; shift
    local t0 t1; t0=$(date +%s%N)
    dd if=/dev/zero bs=51200 count=600 oflag=dsync "$@" 2>/dev/null
    t1=$(date +%s%N)
    echo "RESULT crit=dsync case=$l per_write_us=$(( (t1 - t0) / 600 / 1000 ))"
  }
  for r in 1 2 3; do
    rm -f $MNT/a $MNT/k
    dsync append of=$MNT/a
    dsync overwrite of=$MNT/a conv=notrunc
    fallocate -n -l 64M $MNT/k
    dsync append_keepsize of=$MNT/k conv=notrunc
    # Inside the file's size, into unwritten extents (fallocate without
    # KEEP_SIZE), and into zeros written and synced before.
    rm -f $MNT/u $MNT/z
    fallocate -l 64M $MNT/u
    dsync overwrite_unwritten of=$MNT/u conv=notrunc
    dd if=/dev/zero of=$MNT/z bs=1M count=64 conv=fsync 2>/dev/null
    dsync overwrite_zeros of=$MNT/z conv=notrunc
  done
  rm -f $MNT/a $MNT/k $MNT/u $MNT/z
  "$BIN/gate2bench" tick --dir $MNT --trials 4 --set "$SET" --arms v5a,v6a,v6noext
  ;;
s1)
  setup_fs
  zstd -q -dc "$INPUT" | tar -xf - -C $MNT
  for k in 1 2 3; do cp $MNT/src.dendro $MNT/v5a$k.dendro; for s in -wal -shm; do [ -e $MNT/src.dendro$s ] && cp $MNT/src.dendro$s $MNT/v5a$k.dendro$s; done; done
  "$BIN/gate2bench" copyforward --src $MNT/src.dendro --dst $MNT/v6c.dendro
  sync
  ls -ls $MNT
  "$BIN/gate2bench" stat v5a1=$MNT/v5a1.dendro v5a2=$MNT/v5a2.dendro v5a3=$MNT/v5a3.dendro v6c=$MNT/v6c.dendro | sed "s/crit=space/crit=S1/"
  "$BIN/gate2bench" fingerprint v5a1=$MNT/v5a1.dendro v6c=$MNT/v6c.dendro
  # The in-place conversion writes its copy the same way; report its space too.
  cp $MNT/src.dendro $MNT/inplace.dendro
  for s in -wal -shm; do [ -e $MNT/src.dendro$s ] && cp $MNT/src.dendro$s $MNT/inplace.dendro$s; done
  "$BIN/gate2bench" inplace --path $MNT/inplace.dendro
  sync
  "$BIN/gate2bench" stat v6i=$MNT/inplace.dendro | sed "s/crit=space/crit=S1inplace/"
  "$BIN/gate2bench" fingerprint v5a1=$MNT/v5a1.dendro v6i=$MNT/inplace.dendro
  ;;
i4)
  setup_fs
  zstd -q -dc "$INPUT" | tar -xf - -C $MNT
  ls -ls $MNT
  # I4: three byte copies and a copy-forward, written in one pass.
  for k in 1 2 3; do cp $MNT/src.dendro $MNT/v5a$k.dendro; for s in -wal -shm; do [ -e $MNT/src.dendro$s ] && cp $MNT/src.dendro$s $MNT/v5a$k.dendro$s; done; done
  "$BIN/gate2bench" copyforward --src $MNT/src.dendro --dst $MNT/v6c.dendro
  sync
  rm -f $MNT/src.dendro*
  ls -ls $MNT
  A="v5a1=$MNT/v5a1.dendro v5a2=$MNT/v5a2.dendro v5a3=$MNT/v5a3.dendro v6c=$MNT/v6c.dendro"
  # Correctness 1: copy-forward and an in-place conversion, each against the source.
  "$BIN/gate2bench" fingerprint v5a1=$MNT/v5a1.dendro v6c=$MNT/v6c.dendro
  cp $MNT/v5a1.dendro $MNT/inplace.dendro
  "$BIN/gate2bench" inplace --path $MNT/inplace.dendro
  "$BIN/gate2bench" fingerprint v5a1=$MNT/v5a1.dendro v6i=$MNT/inplace.dendro
  rm -f $MNT/inplace.dendro*
  # Correctness 2: the same answers.
  oomfirst "$BIN/gate2query-v5" answers $MNT/v5a1.dendro > "$OUT/answers-v5.txt"; rc5=$?
  oomfirst "$BIN/gate2query-v6" answers $MNT/v6c.dendro > "$OUT/answers-v6.txt"; rc6=$?
  # complete=false when either process did not finish (killed, or an error):
  # the answers compared are then only those both printed before it stopped.
  echo "RESULT crit=answers queries=$(wc -l < "$OUT/answers-v5.txt") equal=$(cmp -s "$OUT/answers-v5.txt" "$OUT/answers-v6.txt" && echo true || echo false) rc5=$rc5 rc6=$rc6 complete=$([ $rc5 = 0 ] && [ $rc6 = 0 ] && echo true || echo false)"
  "$BIN/gate2query-v6" list $MNT/v6c.dendro > "$OUT/queries.txt"
  # S1 on I4.
  "$BIN/gate2bench" stat $A | sed 's/crit=space/crit=S1/'
  for c in none linux; do
    "$BIN/gate2bench" open --trials 15 --cold $c --set "$SET" $A
    "$BIN/gate2bench" scan --trials 15 --cold $c --set "$SET" $A
    "$BIN/gate2bench" fetch --trials 15 --cold $c --set "$SET" $A
    "$BIN/gate2bench" convert --trials 15 --cold $c --src $MNT/v5a1.dendro --tmp $MNT
  done
  # Q1, Q2: a fresh process and open per trial, arms rotated.
  ARMS=(v5a1 v5a2 v5a3 v6c)
  for t in $(seq 0 14); do
    for k in 0 1 2 3; do
      arm=${ARMS[$(( (t + k) % 4 ))]}
      case $arm in v5*) q="$BIN/gate2query-v5";; *) q="$BIN/gate2query-v6";; esac
      warm=$MNT/$arm.dendro; cat $warm > /dev/null
      oomfirst "$q" run $MNT/$arm.dendro $arm "$SET" $t $k
    done
  done
  ;;
*) echo "unknown mode $MODE"; exit 1;;
esac
log "done"
