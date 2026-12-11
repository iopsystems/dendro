#!/bin/bash
# Eight `rezolus hindsight` processes against one rezolus agent at a 1 s
# interval, with Gate 2's loadgen, on a fresh ext4 or xfs filesystem:
# v5a, v5b (rezolus-v5), v6main (rezolus-v6main), v6fix (rezolus-v6fix), each
# at a 15-minute and a 4-hour lookback.
#   run.sh <fs> <set> <bin dir> <out dir>
# Env: H_RUN_S, seconds to record (default 25200); H_QUERY_S, the query
# phase's deadline in seconds (default 2700).
# Every 600 s: allocated and apparent bytes (st_blocks * 512 and st_size, the
# file plus -wal and -shm), live bytes (gate2bench live), and each v6
# process's newest space-stats line. Every 60 s: each process's I/O counters,
# the CPU time of its dendro-writer thread and of the whole process
# (schedstat, and utime + stime from /proc/<pid>/stat), VmRSS and VmHWM.
# At the end: each process gets SIGTERM in turn, which makes hindsight dump
# its buffer beside its output path and exit. With the agent, loadgen and
# every hindsight stopped, each dump gets the query bench: Q1 (the dashboard
# sections), Q2 (one histogram query) and R1 (open and list the catalog),
# each in its own process under /usr/bin/time -v, once cold after dropping
# the page cache and three times warm.
set -u
FS=$1 SET=$2 BIN=$3 OUT=$4
RUN_S=${H_RUN_S:-25200}
MNT=/mnt/t
mkdir -p "$OUT"
log() { echo "$(date -u +%FT%TZ) $*"; }
now_ms() { date +%s%3N; }

IMG=/var/tmp/h-fs.img
rm -f $IMG
# Large enough for eight buffers and eight dumps; sparse.
truncate -s 48G $IMG
echo "RESULT crit=image backing=$(findmnt -n -o SOURCE,FSTYPE -T $IMG | tr -s " " :) avail=$(df --output=avail -B1 /var/tmp | tail -1)"
case "$(findmnt -n -o FSTYPE -T $IMG)" in tmpfs|ramfs) echo "IMAGE ON TMPFS"; exit 1;; esac
LOOP=$(losetup --direct-io=on -f --show $IMG)
if [ "$FS" = xfs ]; then mkfs.xfs -q -f "$LOOP"; else mkfs.ext4 -q -F "$LOOP"; fi
mkdir -p $MNT
mount -o discard "$LOOP" $MNT || { echo "MOUNT FAILED"; exit 1; }
echo "RESULT crit=host fs=$FS set=$SET kernel=$(uname -r) host=$(hostname) cpus=$(nproc) mem_kb=$(awk '/MemTotal/ {print $2}' /proc/meminfo) blksz=$(stat -f -c %S $MNT) run_s=$RUN_S clk_tck=$(getconf CLK_TCK) page=$(getconf PAGESIZE)"

systemctl stop rezolus >/dev/null 2>&1 || true
printf '[samplers.cpu_usage]\ntask_attribution = true\n' > /tmp/job/agent.toml
"$BIN/rezolus-v6fix" /tmp/job/agent.toml > "$OUT/agent.log" 2>&1 &
AGENT=$!
for i in $(seq 1 120); do curl -sf http://127.0.0.1:4241/ >/dev/null && break; sleep 1; done
curl -sf http://127.0.0.1:4241/ >/dev/null || { echo "AGENT NOT UP"; tail -20 "$OUT/agent.log"; exit 1; }
log "agent up pid $AGENT"
"$BIN/loadgen" $(( RUN_S + 1200 )) 5 100 5 50 > "$OUT/loadgen.log" 2>&1 &
LOADGEN=$!

ARMS=()
declare -A PID BINOF
for v in v5a v5b v6main v6fix; do
  case $v in v5*) b=rezolus-v5;; *) b=rezolus-$v;; esac
  for lb in 15m 4h; do
    arm=$v-$lb
    ARMS+=("$arm")
    BINOF[$arm]=$b
    mkdir -p $MNT/$arm
    mkdir -p $MNT/dump-$arm
    printf '[general]\nduration = "%s"\nbuffer_dir = "%s"\noutput = "%s"\n' $lb $MNT/$arm $MNT/dump-$arm/snap.dendro > /tmp/job/hs-$arm.toml
  done
done
# Start order rotated by set, so no arm always starts first.
n=${#ARMS[@]}
for k in $(seq 0 $(( n - 1 ))); do
  arm=${ARMS[$(( (k + SET) % n ))]}
  DENDRO_SPACE_STATS=1 "$BIN/${BINOF[$arm]}" hindsight /tmp/job/hs-$arm.toml > "$OUT/hs-$arm.log" 2>&1 &
  PID[$arm]=$!
  echo "RESULT crit=start arm=$arm pid=${PID[$arm]} bin=${BINOF[$arm]}"
done
T0=$(date +%s)
log "hindsight started at $T0"

buf() { ls -d $MNT/$1/.tmp*/hindsight.dendro 2>/dev/null | head -1; }

proc_sample() { # one line per arm: CPU and I/O counters
  local t; t=$(now_ms)
  for arm in "${ARMS[@]}"; do
    local p=${PID[$arm]}
    [ -n "$p" ] && [ -d /proc/$p ] || continue
    local wr=0 wn=0 pr=0
    for d in /proc/$p/task/*; do
      local r; r=$(awk '{print $1}' $d/schedstat 2>/dev/null) || continue
      pr=$(( pr + ${r:-0} ))
      if [ "$(cat $d/comm 2>/dev/null)" = dendro-writer ]; then wr=$(( wr + ${r:-0} )); wn=$(( wn + 1 )); fi
    done
    local io; io=$(awk '{printf "%s=%s ", $1, $2}' /proc/$p/io 2>/dev/null | tr -d ':')
    # Fields after the ")" that ends comm: utime and stime are the 12th and 13th.
    local ut; ut=$(sed 's/.*) //' /proc/$p/stat 2>/dev/null | awk '{print "utime=" $12 " stime=" $13}')
    local mem; mem=$(awk '/^VmRSS:/ {r=$2} /^VmHWM:/ {h=$2} END {print "rss_kb=" r " hwm_kb=" h}' /proc/$p/status 2>/dev/null)
    echo "RESULT crit=proc arm=$arm wall_ms=$t writer_threads=$wn writer_run_ns=$wr proc_run_ns=$pr $ut $mem $io"
  done
}

size_sample() {
  local t; t=$(now_ms)
  local s=$(( ($(date +%s) - T0) ))
  local args=()
  for arm in "${ARMS[@]}"; do
    local f; f=$(buf $arm)
    [ -n "$f" ] && args+=("$arm=$f")
  done
  "$BIN/gate2bench" stat "${args[@]}" | sed "s/^RESULT /RESULT at_s=$s wall_ms=$t /"
  local t1; t1=$(now_ms)
  # One process per archive: a failed open loses that arm's sample only.
  for a in "${args[@]}"; do
    timeout 300 "$BIN/gate2bench" live "$a" | sed "s/^RESULT /RESULT at_s=$s wall_ms=$t /"
  done
  echo "RESULT crit=live_cost at_s=$s ms=$(( $(now_ms) - t1 ))"
  for arm in "${ARMS[@]}"; do
    case $arm in v6*) ;; *) continue;; esac
    local f; f=$(buf $arm)
    [ -n "$f" ] && [ -e "$f.space-stats" ] && echo "RESULT crit=stats at_s=$s arm=$arm line=$(tail -1 "$f.space-stats" | tr -d ' ')"
  done
  df -B1 --output=used,avail $MNT | tail -1 | awk -v s=$s '{print "RESULT crit=df at_s=" s " used=" $1 " avail=" $2}'
}

next_size=$(( T0 + 600 ))
while [ $(date +%s) -lt $(( T0 + RUN_S )) ]; do
  proc_sample
  for arm in "${ARMS[@]}"; do
    if [ -n "${PID[$arm]}" ] && ! kill -0 ${PID[$arm]} 2>/dev/null; then
      wait ${PID[$arm]}; rc=$?
      echo "RESULT crit=early_exit arm=$arm exit=$rc at_s=$(( $(date +%s) - T0 ))"
      tail -5 "$OUT/hs-$arm.log"
      PID[$arm]=""
    fi
  done
  if [ $(date +%s) -ge $next_size ]; then
    size_sample
    next_size=$(( next_size + 600 ))
  fi
  d=$(( 60 - ( ($(date +%s) - T0) % 60 ) ))
  sleep $d
done
@@END@@