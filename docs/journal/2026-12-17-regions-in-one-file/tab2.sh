#!/bin/sh
# Tabulate grid2.sh output, one line per run: retention, zeros, carry,
# index sources, size, F, allocated mean and max (MB), allocated over C,
# margin to 1.25 x C (MB, negative fails), appended (MB an hour) over C,
# row carry and blob copy (MB an hour), regions in use (mean), header
# vector changes an hour. C: 44.5 / 866.2 at 15 min, 170.1 / 970.7 at 4 h.
# Usage: tab2.sh <grid2 output>
awk '{delete v; for(i=3;i<NF;i+=2) v[$i]=$(i+1);
  c = ($1=="15m") ? 44.5 : 170.1; ca = ($1=="15m") ? 866.2 : 970.7;
  a = v["a_alloc_mean"]/1e6;
  if (v["zeros_MiB"]=="") { v["zeros_MiB"]=0; v["carry"]="victim"; v["index_sources"]=1; v["vec_changes_h"]="-" }
  if ($1=="24h") { printf "24h  Z=%s %-6s S=%-2s F=%-4s alloc_end=%7.1f live_end=%7.1f ratio=%.2f apparent=%7.1f\n", v["zeros_MiB"], v["carry"], v["S_MiB"], v["F"], v["end_in_use"]/1e6, v["end_live"]/1e6, v["end_in_use"]/v["end_live"], v["end_b_file"]/1e6; next }
  printf "%-4s Z=%s %-6s k=%s S=%-2s F=%-4s alloc=%6.1f [%6.1f] xC=%.2f margin=%6.1f app=%6.1f xC=%.2f carry=%5.1f copy=%5.1f regions=%5.1f vec_h=%6s\n",
    $1, v["zeros_MiB"], v["carry"], v["index_sources"], v["S_MiB"], v["F"], a, v["a_alloc_max"]/1e6, a/c, 1.25*c - a,
    v["app_total_h"]/1e6, v["app_total_h"]/1e6/ca, v["app_carry_h"]/1e6, v["app_copy_h"]/1e6, v["files_mean"], v["vec_changes_h"]}' "$1"
