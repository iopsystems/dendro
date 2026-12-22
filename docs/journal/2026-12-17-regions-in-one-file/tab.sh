#!/bin/sh
# Tabulate grid.sh output: sizes in MB (10^6 bytes), appended in MB per
# hour of row time. alloc is B's allocated bytes (regions in use, free
# regions punched); apparent is the file's length (highest region used).
# Usage: tab.sh <grid output>
awk '{delete v; for(i=3;i<NF;i+=2) v[$i]=$(i+1); printf "%-4s S=%-3s F=%-4s alloc=%6.1f allocmax=%6.1f apparent=%7.1f live=%6.1f regions=%5.1f/%d commits=%5.1f idx=%5.1f carry=%5.1f copy=%6.1f total=%6.1f rowRW=%.3f maxR=%d blobRW=%.3f maxB=%d cleans=%d endalloc=%.1f endapparent=%.1f endlive=%.1f\n", $1, v["S_MiB"], v["F"], v["a_alloc_mean"]/1e6, v["a_alloc_max"]/1e6, v["b_file_mean"]/1e6, v["live_mean"]/1e6, v["files_mean"], v["files_max"], v["app_commits_h"]/1e6, v["app_index_h"]/1e6, v["app_carry_h"]/1e6, v["app_copy_h"]/1e6, v["app_total_h"]/1e6, v["row_rewrites_per_byte"], v["max_row_copies"], v["blob_rewrites_per_byte"], v["max_blob_copies"], v["cleans"], v["end_in_use"]/1e6, v["end_b_file"]/1e6, v["end_live"]/1e6}' "$1" | sort -s -k1,1
