#!/bin/sh
# The third round's runs: the long-recording Index limit.
# Usage: grid3.sh <regionmodel> <recording>
# Each line is prefixed with a label. INDEX lines are samples every 6 hours
# (see regionmodel.rs's third-round options); OVERFLOW ends a run.
B=$1; R=$2
export REGION_ZEROS_MIB=8 REGION_CARRY=stream
# 1. A linear recording run until a record no longer fits a region, with
#    the round-2 Index (64 bytes a segment) and the draft's (72 bytes, and
#    the Regions section); and with a cleaning's Index moved to the next
#    region when it does not fit (same result: the pair never binds).
for SEQ in 0 1; do for S in 8 16; do
  REGION_INDEX_SEQ=$SEQ REGION_INDEX_LOG=21600 $B $R 2592000 108000 2592000 $S 1.2 3600 0 | sed "s/^/limit seq=$SEQ S=$S /"
done; done
for S in 8 16; do
  REGION_INDEX_CHANGE=1 REGION_INDEX_SEQ=1 REGION_INDEX_LOG=21600 $B $R 2592000 108000 2592000 $S 1.2 3600 0 | sed "s/^/change S=$S /"
done
# 2. The recommended fix: Index parts, the Index capped at 2 MiB, 14 days.
for S in 8 16; do
  REGION_INDEX_PARTS=2048 REGION_INDEX_SEQ=1 REGION_INDEX_LOG=21600 $B $R 1209600 108000 1209600 $S 1.2 3600 0 | sed "s/^/parts S=$S /"
done
# 3. The settled buffers, 8 MiB at F 1.15 to 1.25: the draft's Index
#    (seq), with and without parts. Parts never start below 2 MiB, so the
#    two lines of each pair are the same.
for P in 0 2048; do for F in 1.15 1.2 1.25; do
  echo "buffer parts=$P 15m $(REGION_INDEX_PARTS=$P REGION_INDEX_SEQ=1 $B $R 1800 108000 900 8 $F 60)"
  echo "buffer parts=$P 4h $(REGION_INDEX_PARTS=$P REGION_INDEX_SEQ=1 $B $R 57600 108000 14400 8 $F 300)"
done; done
# 4. The 24-hour linear recording at 4 MiB, the round-2 Index and the
#    draft's: where the model stops, if it does.
for SEQ in 0 1; do
  REGION_INDEX_SEQ=$SEQ REGION_INDEX_LOG=21600 $B $R 86400 108000 86400 4 1.2 3600 0 | sed "s/^/four seq=$SEQ /"
done
