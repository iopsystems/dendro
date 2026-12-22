#!/bin/sh
# The sixth round's runs: buffers whose Index forms parts, so that
# retention's drops and cleaning's moves edit them (draft §R3.1, choice 12).
# Usage: grid5.sh <regionmodel> <recording>
# grid4.sh's runs never rewrite or drop a part: its one-source buffers stay
# below the 2 MiB cap and form no part, and its linear recordings drop
# nothing. A buffer of a day or more holds enough segments for parts.
# Each run is made with the dead prefix exempt (the draft) and without
# (REGION_PART_NOPREFIX=1, round 4's rule).
B=$1; R=$2
export REGION_ZEROS_MIB=8 REGION_CARRY=stream REGION_INDEX_SEQ=1 REGION_INDEX_PARTS=2048 REGION_PART_EDITS=1
for W in 86400 259200; do
  for S in 8 16; do
    for NP in 0 1; do
      echo "buffer window=$W S=$S noprefix=$NP $(REGION_PART_NOPREFIX=$NP $B $R $((W * 2)) 108000 $W $S 1.2 3600)"
    done
  done
done
