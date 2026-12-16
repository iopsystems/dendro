#!/bin/sh
# Per rebase copy in a replay_carry trace (run with measure.patch): the
# copy's commit records, their bytes, the largest one, and how many times
# the copy checks its deadline under the rule in `dense::Batcher::flush`:
# before the first commit, then before each commit that takes the bytes
# committed since the last check past 64 MiB. Counted on record lengths,
# which are blob bytes plus framing. A copy before this change checked
# before every commit; with commits of up to 64 MiB that is about the
# same count.
#
# Usage: copies.sh <trace>
awk '
function done() {
    if (n) printf "copy %d: commits %d bytes %d max %d checks %d\n", ++c, n, b, mx, ck
    n = 0; b = 0; mx = 0; ck = 0; un = -1
}
BEGIN { un = -1 }
/^MEASURE_RECORD/ {
    if ($4 != 2) { done(); next }
    if ($2 != 2) next
    n++; b += $3; if ($3 > mx) mx = $3
    if (un < 0 || un + $3 > 64 * 1048576) { ck++; un = $3 } else un += $3
}
END { done() }' "$1"
