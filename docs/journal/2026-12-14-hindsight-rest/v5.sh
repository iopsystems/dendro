#!/bin/sh
# Summarise one replay_v5 trace (stderr): the mean and max over its samples
# of the database's and the -wal sidecar's allocated bytes, their sum, the
# pages in use and free (as bytes), the segment bytes, and the bytes of rows
# not yet sealed.
# Usage: v5.sh <trace>
awk '
/^V5SAMPLE/ {
    n++
    v["allocated_db"] = $4; v["allocated_wal"] = $6; v["allocated_total"] = $4 + $6
    v["pages_bytes"] = $12 * $16; v["free_bytes"] = $14 * $16
    v["in_use_bytes"] = ($12 - $14) * $16
    v["segments"] = $18; v["unsealed_rows"] = $20
    v["in_use_not_segments_or_rows"] = ($12 - $14) * $16 - $18 - $20
    for (f in v) { sum[f] += v[f]; if (v[f] > mx[f]) mx[f] = v[f] }
}
END {
    printf "samples %d\n", n
    split("allocated_db allocated_wal allocated_total pages_bytes free_bytes in_use_bytes segments unsealed_rows in_use_not_segments_or_rows", o, " ")
    for (i = 1; i <= 9; i++) printf "%-28s mean %12.0f  max %12.0f\n", o[i], sum[o[i]] / n, mx[o[i]]
}' "$1"
