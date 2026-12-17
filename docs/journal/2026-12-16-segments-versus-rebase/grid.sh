#!/bin/sh
# Every option-A/B model run of the entry. Usage: grid.sh <segmodel> <recording>
B=$1; R=$2
for S in 16 64 256; do for F in 1.5 1.25 2 inf; do
  echo "15m $($B $R 1800 108000 900 $S $F 60)"
  echo "4h $($B $R 57600 108000 14400 $S $F 300)"
  echo "24h $($B $R 86400 108000 86400 $S $F 3600 0)"
done; done
