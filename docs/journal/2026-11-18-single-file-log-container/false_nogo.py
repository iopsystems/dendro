"""False NO-GO rate of the criteria's timing rule when v6 equals v5.

Each arm's figure is the median of 15 trial values drawn from one normal
distribution. The rule fails when v6 > reference + floor, where the
reference is the median of the v5 arms' figures and the floor is their
largest pairwise difference (the 3% minimum effect is left out, so this is
the rate the minimum effect has to remove).

Usage: python3 -I false_nogo.py [repetitions]
"""
import random
import statistics
import sys

reps = int(sys.argv[1]) if len(sys.argv) > 1 else 200_000
rng = random.Random(1)


def figure():
    return statistics.median(rng.gauss(0, 1) for _ in range(15))


def fails(v5_arms):
    v5 = [figure() for _ in range(v5_arms)]
    floor = max(v5) - min(v5)
    return figure() > statistics.median(v5) + floor


for arms in (2, 3):
    p = sum(fails(arms) for _ in range(reps)) / reps
    print(f"{arms} v5 arms: one set {p:.2%}, reproduced in a second set {p*p:.2%}, "
          f"at least one of 87 comparisons after reproduction {1-(1-p*p)**87:.0%}")
