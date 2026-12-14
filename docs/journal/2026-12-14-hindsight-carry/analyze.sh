#!/bin/sh
# Summarise one replay_carry trace (stderr) over the measured second half.
# Usage: analyze.sh <trace> <hours of row time in the measured half>
# Prints the mean and max of each SAMPLE field and of the MEASURE_SPACE line
# just before it, the HOLD means, and bytes appended per hour of row time by
# record kind (2 Commit, 3 Index, 4 Closed, 5 Superseded), with carry
# commits and a rebase's copy apart.
awk -v hours="$2" '
/^MEASURE_SPACE/ { sl = $3; srr = $5; sr = $7; ss = $9; sro = $11 }
/^MEASURE_BEGIN/ { on = 1; next }
/^MEASURE_END/ { on = 0 }
on && /^MEASURE_RECORD/ {
    k = ($2 == 2 ? "commit" : ($2 == 3 ? "index" : "kind" $2))
    if ($4 == 1) k = "carry"
    if ($4 == 2) k = "rebase_" k
    app[k] += $3; tot += $3
}
/^SAMPLE/ {
    n++
    v["allocated"] = $4; v["apparent"] = $6; v["live"] = $10
    v["live_segments"] = ss; v["live_rows"] = sr; v["live_row_records"] = srr
    v["live_other"] = sl - srr - ss
    # measure.patch adds the records holding only rows; measure-before.patch
    # does not.
    if (sro != "") v["live_rows_only_records"] = sro
    for (f in v) { sum[f] += v[f]; if (v[f] > mx[f]) mx[f] = v[f] }
    reb = $16
}
/^HOLD/ { h++; age += $6; within += $8; held += $10; unsealed += $12 }
END {
    printf "samples %d rebases_at_end %d\n", n, reb
    split("allocated apparent live live_segments live_rows live_row_records live_other", order, " ")
    for (i = 1; i <= 7; i++) { f = order[i]; printf "%-18s mean %12.0f  max %12.0f\n", f, sum[f] / n, mx[f] }
    f = "live_rows_only_records"
    if (f in sum) printf "%-18s mean %12.0f  max %12.0f\n", f, sum[f] / n, mx[f]
    if (h) printf "hold: mean age %.1f ticks, streams within 5 ticks %.1f, their unsealed bytes %.0f of %.0f\n", age / h, within / h, held / h, unsealed / h
    for (k in app) printf "appended %-8s %14.0f B/h\n", k, app[k] / hours
    printf "appended %-8s %14.0f B/h\n", "total", tot / hours
}' "$1"
