#!/bin/sh
# Every model run of the entry. Usage: grid.sh <regionmodel> <recording>
B=$1; R=$2
for S in 4 16 64; do for F in 1.5 1.25 1.1 2; do
  echo "15m $($B $R 1800 108000 900 $S $F 60)"
  echo "4h $($B $R 57600 108000 14400 $S $F 300)"
done; for F in 1.5 1.25; do
  echo "24h $($B $R 86400 108000 86400 $S $F 3600 0)"
done; done
