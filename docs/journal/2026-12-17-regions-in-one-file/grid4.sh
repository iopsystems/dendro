#!/bin/sh
# The fourth round's runs: the parts' frozen entries (draft §R3.1).
# Usage: grid4.sh <regionmodel> <recording>
# See regionmodel.rs's fourth-round options. Every run uses the draft's
# Index (REGION_INDEX_SEQ=1), 8 MiB of zeros ahead and the stream carry.
B=$1; R=$2
export REGION_ZEROS_MIB=8 REGION_CARRY=stream REGION_INDEX_SEQ=1
# 1. The 14-day linear recording with parts (grid3.sh's "parts" runs),
#    now with edits: a part's entry of a segment cleaning moves is marked
#    dead and stated inline again, and a half-dead part is rewritten.
for S in 8 16; do
  REGION_INDEX_PARTS=2048 REGION_PART_EDITS=1 REGION_INDEX_LOG=21600 $B $R 1209600 108000 1209600 $S 1.2 3600 0 | sed "s/^/edits S=$S /"
done
# 2. One-source buffers at 8 MiB, F 1.2, with every option on: the Index
#    (1.1 MB) stays below the 2 MiB cap, so these equal grid3.sh's.
echo "buffer edits 15m $(REGION_INDEX_PARTS=2048 REGION_PART_EDITS=1 REGION_META_PARTS=1 $B $R 1800 108000 900 8 1.2 60)"
echo "buffer edits 4h $(REGION_INDEX_PARTS=2048 REGION_PART_EDITS=1 REGION_META_PARTS=1 $B $R 57600 108000 14400 8 1.2 300)"
# 3. Several-source 4-hour buffers (the Index's metadata k times the
#    recording's, the same rows), with segment and metadata parts. Without
#    parts, the comparison is grid2.sh's several-source runs (64-byte
#    entries). Here only 2 sources are run without parts: a first version
#    of this script also ran 4 sources at 8 MiB and F 1.15 without parts,
#    with the draft's 72-byte entries, and that run had not finished after
#    12 minutes (others take seconds); it was stopped and not investigated.
for KS in "2 8" "4 8" "8 8" "2 16" "4 16" "8 16"; do
  set -- $KS
  for F in 1.15 1.2 1.25; do
    if [ "$1" = 2 ]; then
      echo "sources=$1 parts=off 4h $(REGION_INDEX_SOURCES=$1 $B $R 57600 108000 14400 $2 $F 300)"
    fi
    echo "sources=$1 parts=on 4h $(REGION_INDEX_SOURCES=$1 REGION_INDEX_PARTS=2048 REGION_PART_EDITS=1 REGION_META_PARTS=1 $B $R 57600 108000 14400 $2 $F 300)"
  done
done
