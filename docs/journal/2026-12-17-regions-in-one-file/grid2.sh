#!/bin/sh
# The second round's sweep. Usage: grid2.sh <regionmodel> <recording>
# Each line is prefixed with the retention, the zeros ahead in MiB and the
# carry rule (see regionmodel.rs's options). "victim" is the first round's
# carry, which FORMAT-v6 §3.2 does not allow; "stream" is the design's.
B=$1; R=$2
for Z in 0 2 8; do for C in victim stream; do
  for S in 4 6 8 10 12 16 24 32; do
    for F in 1.1 1.15 1.2 1.25 1.3 1.35 1.4 1.45 1.5; do
      echo "15m $(REGION_ZEROS_MIB=$Z REGION_CARRY=$C $B $R 1800 108000 900 $S $F 60)"
      echo "4h $(REGION_ZEROS_MIB=$Z REGION_CARRY=$C $B $R 57600 108000 14400 $S $F 300)"
    done
  done
done; done
# The linear 24-hour recording (rule 3), the design's options.
# Not 4 MiB. Corrected in round 3: this said the Index is about 1.9 MB at
# 24 hours and a region-start and a cleaning's Index do not fit 4 MiB
# together. The Index is 2.8 MB (3.0 MB with the draft's seq), and what
# stops a 4 MiB run is one Index and the next commit (grid3.sh).
for S in 6 8 12 16; do for F in 1.1 1.15 1.2 1.25 1.3; do
  echo "24h $(REGION_ZEROS_MIB=8 REGION_CARRY=stream $B $R 86400 108000 86400 $S $F 3600 0)"
done; done
# Files with several sources: the Index's fixed part k times larger.
# The Index must fit half a region (draft §R2.1): 4 sources need 8 MiB or
# more, and 8 sources 16 MiB or more. 4 sources at 6 MiB is left out for
# another reason: the model does not split a seal batch (the writer would,
# draft §R6.2), and a 5.5 MB seal commit does not fit beside a 3.2 MB Index.
for KS in "2 6" "2 8" "2 12" "2 16" "4 8" "4 12" "4 16" "8 16" "2 32" "4 32" "8 32" "2 64" "4 64" "8 64"; do
  set -- $KS
  for F in 1.1 1.15 1.2 1.25 1.3; do
    echo "4h $(REGION_ZEROS_MIB=8 REGION_CARRY=stream REGION_INDEX_SOURCES=$1 $B $R 57600 108000 14400 $2 $F 300)"
  done
done
