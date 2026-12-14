#!/bin/sh
# Split the live bytes of one replay_carry trace, run with measure.patch,
# DENDRO_MEASURE_INDEX=1 and REPLAY_DUMP=1, by record kind and by what pins
# each record, over the samples in the measured half.
#
# Usage: rest.sh <trace> <window ticks> <sample ticks> [top=0]
#
# A record's provenance comes from the MEASURE_RECORD line that appended it
# in the current file: "copy" for a rebase's copy, "carry" for a carry,
# "append" for everything else. A rebase starts a new file, so the table of
# offsets restarts with each copy that was renamed into place; a copy the
# writer abandoned (its deadline passed) leaves the table as it was.
#
# Each live record falls in one class:
#   header, index (the newest), index-old (another index still listed),
#   rows (holds a live row; outside "the rest"),
#   seg (holds a live segment and no live row), split further by whether
#     every live segment in it belongs to an `/occupants` stream,
#   pin (only a carry, reset or caller-run pin), none (no pin at all).
# For a record outside "rows", its share of the rest is its length minus the
# live segment bytes in it.
#
# Prints, per class, the mean over samples of the record count, the bytes of
# those records, and their share of the rest; and analyze.sh's definition of
# the rest (live - records holding a live row - all segment bytes), which
# also subtracts the segments that sit in records holding a live row.
# With SERIES=1 in the environment, also prints one SERIES line per sample:
# the tick, the rebases so far, and the rest by provenance.
# With top > 0, prints the `top` records with the largest rest at the sample
# where the rest is largest.
awk -v window="$2" -v sample="$3" -v top="${4:-0}" -v series="${SERIES:-0}" '
function cls(   c) {
    if (kind == 1) return "header"
    if (kind == 3) return newest ? "index" : "index-old"
    if (rows > 0) return "rows"
    if (seg > 0) return (occ == seg ? "seg-occupants-only" : "seg")
    if (carry + rf + caller > 0) return "pin"
    return "none"
}
# Each dump precedes its SAMPLE line, so its tick is that of the previous SAMPLE
# plus the sample interval.
/^MEASURE_BEGIN/ { on = 1; T = $2 + sample }
/^MEASURE_RECORD/ {
    kind_ = $2; tag = $4; at = $5
    # `Superseded` goes to the old file after the rename: not this file.
    if (kind_ == 5) next
    if (tag == 2) {
        if (!pending) { delete pend; pending = 1 }
        pend[at] = 1; pend_end = at + $3
        next
    }
    if (pending) {
        # The first record after a copy continues the new file only if the
        # rename happened; after an abandoned copy it continues the old one.
        if (at == pend_end) { delete prov; for (o in pend) prov[o] = "copy" }
        else abandoned++
        pending = 0
    }
    prov[at] = (tag == 1 ? "carry" : "append")
    next
}
/^MEASURE_SPACE/ { sl = $3; srr = $5; ss = $9; next }
/^MEASURE_REC / {
    at = $2; len = $4; kind = $6; newest = $10; rows = $12
    seg = $16; segb = $20; nstreams = $22; occ = $24
    first = $26; last = $28; occlast = $30; othlast = $32
    carry = $42; rf = $44; caller = $46
    c = cls()
    p = (at in prov) ? prov[at] : "unknown"
    k = p " " c
    n_[k]++; b_[k] += len
    r = 0
    if (c != "rows") { r = len - segb; rest_[k] += r; rest += r; prest[p] += r }
    else segrows += segb
    if (top > 0) {
        nr++
        line[nr] = sprintf("%d %s %s len %d rest %d segs %d streams %d occ_segs %d oldest_age %d newest_age %d occ_newest_age %d other_newest_age %d carry %d rows_from %d caller %d", at, p, c, len, r, seg, nstreams, occ, first < 0 ? -1 : T - first, last < 0 ? -1 : T - last, occlast < 0 ? -1 : T - occlast, othlast < 0 ? -1 : T - othlast, carry, rf, caller)
        lrest[nr] = r
    }
    next
}
/^SAMPLE/ {
    t = $2; T = t + sample
    if (on) {
        n++
        for (k in n_) { N[k] += n_[k]; B[k] += b_[k]; R[k] += rest_[k]; seen[k] = 1 }
        a = sl - srr - ss
        A += a; REST += rest; SR += segrows
        if (series) printf "SERIES %d rebases %d rest %d copy %d carry %d append %d\n", t, $16, rest, prest["copy"], prest["carry"], prest["append"]
        if (rest > maxrest) { maxrest = rest; maxt = t
            if (top > 0) { delete best; nb = nr; for (i = 1; i <= nr; i++) { best[i] = line[i]; brest[i] = lrest[i] } }
        }
    }
    delete n_; delete b_; delete rest_; delete prest; rest = 0; segrows = 0; nr = 0; delete line; delete lrest
    next
}
END {
    printf "samples %d, window %d ticks\n", n, window
    printf "%-30s %10s %14s %14s\n", "provenance class", "records", "bytes", "rest"
    for (k in seen) printf "%-30s %10.1f %14.0f %14.0f\n", k, N[k] / n, B[k] / n, R[k] / n
    printf "rest by class (sum of the rows above) %14.0f\n", REST / n
    printf "segment bytes in records holding a live row %14.0f\n", SR / n
    printf "analyze.sh rest (live - row records - segments) %14.0f\n", A / n
    printf "largest rest %d at tick %d\n", maxrest, maxt
    printf "abandoned copies %d\n", abandoned
    if (top > 0) {
        # Sort best by rest, descending (simple selection of the top).
        for (j = 1; j <= top && j <= nb; j++) {
            m = 0
            for (i = 1; i <= nb; i++) if ((i in brest) && (m == 0 || brest[i] > brest[m])) m = i
            print "  " best[m]; delete brest[m]
        }
    }
}' "$1"
