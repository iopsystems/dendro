#!/bin/sh
# The second round's sweep. Usage: grid2.sh <regionmodel> <recording>
# Each line is prefixed with the retention, the zeros ahead in MiB and the
# carry rule (see regionmodel.rs's options). "victim" is the first round's
# carry, which FORMAT-v6 §3.2 does not allow; "stream" is the design's.
B=$1; R=$2
for Z in 0 2 8; do for C in victim stream; do
  for S in 4 6 8 10 12 16 24 32; do
    for F in 1.15 1.2 1.25 1.3 1.35 1.4 1.5; do
      echo "15m $(REGION_ZEROS_MIB=$Z REGION_CARRY=$C $B $R 1800 108000 900 $S $F 60)"
      echo "4h $(REGION_ZEROS_MIB=$Z REGION_CARRY=$C $B $R 57600 108000 14400 $S $F 300)"
    done
  done
done; done
# The linear 24-hour recording (rule 3), the design's options.
for S in 8 12 16; do for F in 1.2 1.25 1.3; do
  echo "24h $(REGION_ZEROS_MIB=8 REGION_CARRY=stream $B $R 86400 108000 86400 $S $F 3600 0)"
done; done
# Files with several sources: the Index's fixed part k times larger.
for K in 2 4 8; do for S in 16 32 64; do
  echo "4h $(REGION_ZEROS_MIB=8 REGION_CARRY=stream REGION_INDEX_SOURCES=$K $B $R 57600 108000 14400 $S 1.25 300)"
done; done
