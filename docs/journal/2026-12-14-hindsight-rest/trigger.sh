#!/bin/sh
# Live bytes and log length at each rebase while writing, from one
# replay_carry trace (stderr, with DENDRO_MEASURE_INDEX=1).
# Usage: trigger.sh <trace>
# Prints each MEASURE_SPACE line at which live bytes fell by more than 20 MB
# (a copy commit dying), and the live bytes and log length at the last
# MEASURE_SPACE line before each rebase's copy starts. The log length is the
# end of the newest record that is not part of a copy.
awk '
/^SAMPLE/ { s = $2 }
/^MEASURE_RECORD/ {
    if ($4 == 2 && $5 == 168)
        printf "rebase starts after sample %s: live %d log %d log/16 %d\n", s, live, logend, logend / 16
    if ($4 != 2) logend = $5 + $3
}
/^MEASURE_SPACE/ {
    if (prev && prev - $3 > 20000000)
        printf "after sample %s: live %d -> %d, log %d, log/16 %d\n", s, prev, $3, logend, logend / 16
    if ($3 > maxlive) maxlive = $3
    prev = $3; live = $3
}
END { printf "largest live in any MEASURE_SPACE line: %d\n", maxlive }
' "$1"
