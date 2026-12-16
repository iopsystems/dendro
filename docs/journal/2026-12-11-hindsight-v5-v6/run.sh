#!/bin/bash
# `rezolus hindsight` processes against one rezolus agent at a 1 s interval,
# with Gate 2's loadgen, each lookback on its own fresh filesystem (a sparse
# image on /var/tmp, loop-mounted): v5a, v5b (rezolus-v5), v6main, v6carry
# and v6cc (rezolus-<arm>), one process per arm per lookback.
#   run.sh <set> <bin dir> <out dir>
# Env: H_PLAN, the lookbacks and the filesystem each runs on (default
# "4h:ext4 15m:xfs"); H_RUN_S, seconds to record (default 57600); H_QUERY_S,
# the query phase's deadline in seconds (default 2700); H_AGENT_PORT, the
# port the harness's agent listens on and the hindsight processes read
# (default 4241, the system agent's port, as the first runs did). SystemsLab's
# job-wide recorder (`rezolus record --url http://0.0.0.0:4241`) records
# whatever answers on 4241 into a file on the /tmp tmpfs. With any other port,
# the host's rezolus service is stopped and a second rezolus-v6main with no
# per-cgroup and no per-task series answers on 4241 for the recorder: the
# loadgen's churn (a new cgroup per job, about 5 a second) recorded with
# per-cgroup series, as the host's agent and this one export them by
# default, grew the recorder's file, and with it shmem, by about 0.9 GB/h.
# Every 600 s: allocated and apparent bytes (st_blocks * 512 and st_size;
# the file, -wal and -shm summed and each alone), each file's extents below
# and beyond its size (eofmap, FIEMAP), live bytes (gate2bench live), and
# each v6 process's newest space-stats line. Every 60 s: each process's I/O
# counters, the CPU time of its dendro-writer thread and of the whole
# process (schedstat, and utime + stime from /proc/<pid>/stat), VmRSS and
# VmHWM. The space-stats files, with one line per rebase tried, are copied
# out before the dumps.
# At the end: each process gets SIGTERM in turn, which makes hindsight dump
# its buffer beside its output path and exit. With the agent, loadgen and
# every hindsight stopped, each dump gets the query bench: Q1 (the dashboard
# sections), Q2 (one histogram query) and R1 (open and list the catalog),
# each in its own process under /usr/bin/time -v, once cold after dropping
# the page cache and three times warm.
set -u
SET=$1 BIN=$2 OUT=$3
PLAN=${H_PLAN:-4h:ext4 15m:xfs}
RUN_S=${H_RUN_S:-57600}
mkdir -p "$OUT"
log() { echo "$(date -u +%FT%TZ) $*"; }
now_ms() { date +%s%3N; }

# Free space for the images' contents: the first run's peak was 1.13 GB
# used for eight buffers and their dumps (four at 4 hours); five arms per
# lookback at 4 hours plus five at 15 minutes need well under 3 GiB.
NEED=$(( 3 << 30 ))
AVAIL=$(df --output=avail -B1 /var/tmp | tail -1)
echo "RESULT crit=image backing=$(findmnt -n -o SOURCE,FSTYPE -T /var/tmp | tr -s " " :) avail=$AVAIL need=$NEED"
case "$(findmnt -n -o FSTYPE -T /var/tmp)" in tmpfs|ramfs) echo "IMAGE ON TMPFS"; exit 1;; esac
[ "$AVAIL" -ge "$NEED" ] || { echo "RESULT crit=nospace avail=$AVAIL need=$NEED"; exit 1; }
declare -A MNTOF FSOF
LBS=()
for pf in $PLAN; do
  lb=${pf%%:*} fs=${pf#*:}
  LBS+=("$lb")
  FSOF[$lb]=$fs
  img=/var/tmp/h-$lb.img
  rm -f $img
  # Sparse; 16 GiB is several times what five buffers and their dumps use.
  truncate -s 16G $img
  loop=$(losetup --direct-io=on -f --show $img)
  if [ "$fs" = xfs ]; then mkfs.xfs -q -f "$loop"; else mkfs.ext4 -q -F "$loop"; fi
  MNTOF[$lb]=/mnt/t-$lb
  mkdir -p ${MNTOF[$lb]}
  mount -o discard "$loop" ${MNTOF[$lb]} || { echo "MOUNT FAILED"; exit 1; }
  echo "RESULT crit=fs lb=$lb fs=$fs mnt=${MNTOF[$lb]} opts=$(findmnt -n -o OPTIONS ${MNTOF[$lb]}) blksz=$(stat -f -c %S ${MNTOF[$lb]})"
done
echo "RESULT crit=host set=$SET plan=$(echo $PLAN | tr ' ' ,) kernel=$(uname -r) host=$(hostname) cpus=$(nproc) mem_kb=$(awk '/MemTotal/ {print $2}' /proc/meminfo) run_s=$RUN_S clk_tck=$(getconf CLK_TCK) page=$(getconf PAGESIZE)"

PORT=${H_AGENT_PORT:-4241}
RECAGENT=
if [ "$PORT" = 4241 ]; then
  systemctl stop rezolus >/dev/null 2>&1 || true
  printf '[samplers.cpu_usage]\ntask_attribution = true\n' > /tmp/job/agent.toml
else
  systemctl stop rezolus >/dev/null 2>&1 || true
  printf '[general]\nlisten = "0.0.0.0:4241"\n\n[defaults]\ncgroup_attribution = false\n\n[samplers.cpu_perf]\nenabled = false\n' > /tmp/job/rec-agent.toml
  "$BIN/rezolus-v6main" /tmp/job/rec-agent.toml > "$OUT/rec-agent.log" 2>&1 &
  RECAGENT=$!
  for i in $(seq 1 120); do curl -sf http://127.0.0.1:4241/ >/dev/null && break; sleep 1; done
  echo "RESULT crit=sysagent port=4241 pid=$RECAGENT service=$(systemctl is-active rezolus 2>&1) up=$(curl -sf -o /dev/null http://127.0.0.1:4241/ && echo true || echo false)"
  printf '[general]\nlisten = "127.0.0.1:%s"\n\n[samplers.cpu_usage]\ntask_attribution = true\n' $PORT > /tmp/job/agent.toml
fi
"$BIN/rezolus-v6main" /tmp/job/agent.toml > "$OUT/agent.log" 2>&1 &
AGENT=$!
for i in $(seq 1 120); do curl -sf http://127.0.0.1:$PORT/ >/dev/null && break; sleep 1; done
curl -sf http://127.0.0.1:$PORT/ >/dev/null || { echo "AGENT NOT UP"; tail -20 "$OUT/agent.log"; exit 1; }
log "agent up pid $AGENT port $PORT"
"$BIN/loadgen" $(( RUN_S + 1200 )) 5 100 5 50 > "$OUT/loadgen.log" 2>&1 &
LOADGEN=$!

ARMS=()
declare -A PID BINOF MNTA
for v in v5a v5b v6main v6carry v6cc; do
  case $v in v5*) b=rezolus-v5;; *) b=rezolus-$v;; esac
  for lb in "${LBS[@]}"; do
    arm=$v-$lb
    ARMS+=("$arm")
    BINOF[$arm]=$b
    MNT=${MNTOF[$lb]}
    MNTA[$arm]=$MNT
    mkdir -p $MNT/$arm
    mkdir -p $MNT/dump-$arm
    printf '[general]\nduration = "%s"\nsource = "127.0.0.1:%s"\nbuffer_dir = "%s"\noutput = "%s"\n' $lb $PORT $MNT/$arm $MNT/dump-$arm/snap.dendro > /tmp/job/hs-$arm.toml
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
echo "RESULT crit=t0 t0_s=$T0 wall_ms=$(( T0 * 1000 ))"
log "hindsight started at $T0"

buf() { ls -d ${MNTA[$1]}/$1/.tmp*/hindsight.dendro 2>/dev/null | head -1; }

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
  for a in "${args[@]}"; do
    local f=${a#*=}
    "$BIN/eofmap" "$f" "$f-wal" "$f-shm" | sed "s/^RESULT /RESULT at_s=$s arm=${a%%=*} /"
  done
  for arm in "${ARMS[@]}"; do
    case $arm in v6*) ;; *) continue;; esac
    local f; f=$(buf $arm)
    [ -n "$f" ] && [ -e "$f.space-stats" ] && echo "RESULT crit=stats at_s=$s arm=$arm line=$(tail -1 "$f.space-stats" | tr -d ' ')"
  done
  for lb in "${LBS[@]}"; do
    df -B1 --output=used,avail ${MNTOF[$lb]} | tail -1 | awk -v s=$s -v lb=$lb '{print "RESULT crit=df at_s=" s " lb=" lb " used=" $1 " avail=" $2}'
  done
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
size_sample
proc_sample
# The space-stats files live in the buffer directories, which hindsight
# removes when it exits.
for arm in "${ARMS[@]}"; do
  f=$(buf $arm)
  [ -n "$f" ] && cp "$f.space-stats" "$OUT/space-stats-$arm" 2>/dev/null
done

# Dumps: SIGTERM makes hindsight write its buffer beside its output path and
# exit. One process at a time, in the start order.
for k in $(seq 0 $(( n - 1 ))); do
  arm=${ARMS[$(( (k + SET) % n ))]}
  p=${PID[$arm]}
  if [ -z "$p" ]; then echo "RESULT crit=dump arm=$arm ok=false reason=not_running"; continue; fi
  t=$(now_ms)
  kill -TERM $p
  w=0
  while kill -0 $p 2>/dev/null && [ $w -lt 1200 ]; do sleep 1; w=$(( w + 1 )); done
  kill -0 $p 2>/dev/null && kill -KILL $p
  wait $p; rc=$?
  PID[$arm]=""
  f=$(ls ${MNTA[$arm]}/dump-$arm/*.dendro 2>/dev/null | head -1)
  echo "RESULT crit=dump arm=$arm ok=$([ $rc = 0 ] && [ -n "$f" ] && echo true || echo false) exit=$rc ms=$(( $(now_ms) - t )) file=${f:-none}"
  tail -3 "$OUT/hs-$arm.log"
done
kill $LOADGEN $AGENT ${RECAGENT:-} 2>/dev/null
wait $LOADGEN $AGENT ${RECAGENT:-} 2>/dev/null
sync
DUMPS=()
for arm in "${ARMS[@]}"; do
  f=$(ls ${MNTA[$arm]}/dump-$arm/*.dendro 2>/dev/null | head -1)
  [ -n "$f" ] && DUMPS+=("$arm=$f")
done
"$BIN/gate2bench" stat "${DUMPS[@]}" | sed 's/crit=space/crit=dumpspace/'
"$BIN/gate2query-v6" list "$(ls ${MNTA[v6cc-${LBS[0]}]}/dump-v6cc-${LBS[0]}/*.dendro | head -1)" > "$OUT/queries.txt" 2>&1
log "query phase"

# Query phase: nothing else runs. Each measurement is its own process, as the
# OOM killer's first choice, under /usr/bin/time -v for its peak RSS.
QDEADLINE=$(( $(date +%s) + ${H_QUERY_S:-2700} ))
dropc() { sync; echo 3 > /proc/sys/vm/drop_caches; }
RC=0
timed() { # <tag> <cmd...>: prints the command's RESULT lines and one crit=time line
  local tag=$1; shift
  local t; t=$(now_ms)
  /usr/bin/time -v -o /tmp/job/time.txt timeout 900 sh -c 'echo 1000 > /proc/self/oom_score_adj; exec "$@"' sh "$@" > /tmp/job/q.out 2> /tmp/job/q.err
  RC=$?
  local ms=$(( $(now_ms) - t ))
  grep '^RESULT ' /tmp/job/q.out
  grep -v '^RESULT ' /tmp/job/q.out /tmp/job/q.err | tail -3
  local rss; rss=$(awk -F': ' '/Maximum resident set size/ {print $2}' /tmp/job/time.txt)
  echo "RESULT crit=time $tag set=$SET rc=$RC wall_ms=$ms maxrss_kb=${rss:-0}"
}
declare -A SKIP
q1() { # <cold|warm> <arm> <file> <trial> <pos>
  local mode=$1 arm=$2 f=$3 trial=$4 pos=$5 q
  case $arm in v5*) q="$BIN/gate2query-v5";; *) q="$BIN/gate2query-v6";; esac
  for attempt in 1 2 3 4 5 6; do
    if [ $mode = cold ]; then dropc; else cat "$f" > /dev/null; fi
    G2Q_SKIP=${SKIP[$arm]:-} timed "q=Q1 mode=$mode arm=$arm trial=$trial pos=$pos attempt=$attempt" "$q" run "$f" "$arm" "$SET" "$trial" "$pos" q1
    [ $RC = 0 ] && return
    # The section started last and not finished is the one that failed.
    local last; last=$(grep '^RESULT crit=Q1start' /tmp/job/q.out | tail -1 | sed 's/.*section=//')
    if [ -z "$last" ] || grep -q "^RESULT crit=Q1 .*section=$last " /tmp/job/q.out; then
      echo "RESULT crit=qfail q=Q1 mode=$mode arm=$arm trial=$trial rc=$RC section=unknown"; return
    fi
    echo "RESULT crit=oom q=Q1 mode=$mode arm=$arm trial=$trial rc=$RC section=$last"
    SKIP[$arm]="${SKIP[$arm]:+${SKIP[$arm]},}$last"
  done
}
one() { # <cold|warm> <arm> <file> <trial> <pos>
  local mode=$1 arm=$2 f=$3 trial=$4 pos=$5 q c
  case $arm in v5*) q="$BIN/gate2query-v5";; *) q="$BIN/gate2query-v6";; esac
  q1 "$@"
  if [ $mode = cold ]; then dropc; else cat "$f" > /dev/null; fi
  timed "q=Q2 mode=$mode arm=$arm trial=$trial pos=$pos" "$q" run "$f" "$arm" "$SET" "$trial" "$pos" q2
  if [ $mode = cold ]; then c=linux; else c=none; cat "$f" > /dev/null; fi
  timed "q=R1 mode=$mode arm=$arm trial=$trial pos=$pos" "$BIN/gate2bench" open --trials 1 --cold $c --set "$SET" "$arm=$f"
}
nd=${#DUMPS[@]}
for trial in 0 1 2 3; do
  mode=warm; [ $trial = 0 ] && mode=cold
  for k in $(seq 0 $(( nd - 1 ))); do
    d=${DUMPS[$(( (k + trial + SET) % nd ))]}
    if [ $(date +%s) -ge $QDEADLINE ]; then echo "RESULT crit=qskip arm=${d%%=*} trial=$trial reason=deadline"; continue; fi
    one $mode "${d%%=*}" "${d#*=}" $trial $k
  done
done
for lb in "${LBS[@]}"; do ls -lsaR ${MNTOF[$lb]} | head -80; done
log "done"
