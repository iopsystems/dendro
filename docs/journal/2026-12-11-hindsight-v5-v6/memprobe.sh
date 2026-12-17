#!/bin/bash
# Which process grows shared memory (tmpfs) during a run. Every <interval>
# seconds until <stop file> exists, prints RESULT lines:
#   crit=mem      MemAvailable, MemFree, Shmem, AnonPages, Cached, the file
#                 LRUs, Slab, SUnreclaim, KernelStack, PageTables and Percpu
#                 (kB, /proc/meminfo)
#   crit=tmpfs    used bytes of each tmpfs mount
#   crit=bigfile  each file over 20 MB on a tmpfs mount, size and path
#   crit=openfd   each open file over 20 MB that is on a tmpfs mount, deleted,
#                 or a memfd: holder pid, comm and size
#   crit=shmrss   the five processes with the most RssShmem
#   crit=rss      the eight processes with the most VmRSS, with its parts
#                 RssAnon, RssFile and RssShmem (kB)
#   crit=conn     each TCP connection to the agent's port, with its process
# At the start it prints once (crit=probe0) what runs and listens on the
# host: rezolus and systemslab processes, listeners, tmpfs mounts.
#   memprobe.sh <interval s> <stop file> <agent port...>
set -u
IV=$1 STOP=$2
shift 2
PORTS=("$@")
T0=$(date +%s)
echo "RESULT crit=probe0 tmpfs=$(findmnt -rn -t tmpfs -o TARGET,SIZE | tr ' \n' ':,')"
ps -eo pid,user,rss,args --no-headers | grep -iE 'rezolus|systemslab' | grep -v grep | sed 's/^/PROBE0 ps /' | cut -c1-400
ss -ltnp 2>/dev/null | sed 's/^/PROBE0 listen /'
systemctl is-active rezolus 2>&1 | sed 's/^/PROBE0 rezolus.service /'
for p in $(pgrep -f -i systemslab); do
  ls -l /proc/$p/fd 2>/dev/null | awk '{print $NF}' | grep '^/' | sort -u | sed "s|^|PROBE0 fd pid=$p comm=$(cat /proc/$p/comm) |"
  tr '\0' '\n' < /proc/$p/environ 2>/dev/null | grep -E '^(TMPDIR|HOME|SYSTEMSLAB)' | sed "s|^|PROBE0 env pid=$p |"
done
while [ ! -e "$STOP" ]; do
  s=$(( $(date +%s) - T0 ))
  awk -v s=$s '/^(MemAvailable|MemFree|Shmem|AnonPages|Cached|Active\(file\)|Inactive\(file\)|Slab|SUnreclaim|KernelStack|PageTables|Percpu):/ {sub(":","",$1); a=a " " $1 "=" $2} END {print "RESULT crit=mem at_s=" s a}' /proc/meminfo
  TM=$(findmnt -rn -t tmpfs -o TARGET)
  for m in $TM; do
    df -B1 --output=used "$m" 2>/dev/null | tail -1 | awk -v s=$s -v m=$m '{print "RESULT crit=tmpfs at_s=" s " mnt=" m " used=" $1}'
    find "$m" -xdev -type f -size +20M -printf "RESULT crit=bigfile at_s=$s size=%s path=%p\n" 2>/dev/null
  done
  find /proc/[0-9]*/fd -maxdepth 1 -type l -printf '%p %l\n' 2>/dev/null | while read -r fd tgt rest; do
    hit=
    case "$tgt $rest" in *"(deleted)"*|/memfd:*) hit=1;; esac
    for m in $TM; do case "$tgt" in "$m"/*) hit=1;; esac; done
    [ -n "$hit" ] || continue
    sz=$(stat -L -c %s "$fd" 2>/dev/null) || continue
    [ "${sz:-0}" -gt $(( 20 << 20 )) ] || continue
    pid=${fd#/proc/}; pid=${pid%%/*}
    echo "RESULT crit=openfd at_s=$s pid=$pid comm=$(cat /proc/$pid/comm 2>/dev/null) size=$sz path=$tgt${rest:+_$rest}"
  done
  for d in /proc/[0-9]*; do
    awk -v p=${d#/proc/} '/^Name:/ {n=$2} /^RssShmem:/ {print $2, p, n}' $d/status 2>/dev/null
  done | sort -rn | head -5 | awk -v s=$s '$1 > 0 {print "RESULT crit=shmrss at_s=" s " kb=" $1 " pid=" $2 " comm=" $3}'
  for d in /proc/[0-9]*; do
    awk -v p=${d#/proc/} '/^Name:/ {n=$2} /^VmRSS:/ {r=$2} /^RssAnon:/ {a=$2} /^RssFile:/ {f=$2} /^RssShmem:/ {m=$2} END {if (r > 0) print r, p, n, a, f, m}' $d/status 2>/dev/null
  done | sort -rn | head -8 | awk -v s=$s '{print "RESULT crit=rss at_s=" s " pid=" $2 " comm=" $3 " rss_kb=" $1 " anon_kb=" $4 " file_kb=" $5 " shmem_kb=" $6}'
  for port in "${PORTS[@]}"; do
    ss -tnp state established "( dport = :$port )" 2>/dev/null | tail -n +2 | awk -v s=$s -v port=$port '{print "RESULT crit=conn at_s=" s " port=" port " local=" $3 " proc=" $NF}'
  done
  sleep $(( IV - ( ($(date +%s) - T0) % IV ) ))
done
