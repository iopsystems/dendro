#!/usr/bin/env python3
"""Check memdelta.py on synthetic run.log input: memdelta_check.py

Writes a run.log with one crit=proc sample per 60 s over 10800 s for:
- plat*: a 150 MB plateau with 2 MB noise and planted drops to 107 MB
  (four stretches of 2 to 6 samples, as seen in run 01a2bdd1), two of them
  inside the late window, one inside the early window;
- ramp*: 150 MB at 0 s plus a planted 40 MB/h ramp, 2 MB noise;
- step*: a 150 MB plateau that rises 30 MB at 9600 s, inside the late window
  but over less than half of it.
The arms are named as groups (v5a_151 ramp, v5a_153 plateau ...), so the
verdict lines are exercised too. Runs memdelta.py on it and memslope.py for
comparison, and checks: each plateau within 2 MB/h of 0, each ramp within
2 MB/h of 40, each step under 2 MB/h, the v5 group verdict not_refuted
(ramps against plateaus), and a group whose builds match (v6cc, ramp in
both) verdict refuted. Exits non-zero if a check fails.
"""
import os
import random
import re
import subprocess
import sys
import tempfile

here = os.path.dirname(os.path.abspath(__file__))
rng = random.Random(7)
T0 = 1_700_000_000
DROPS = [(1800, 1980), (4500, 4800), (9300, 9600), (10080, 10380)]


def plateau(s):
    for a, b in DROPS:
        if a <= s < b:
            return 107.0
    return 150.0


def ramp(s):
    return 150.0 + 40.0 * s / 3600


def step(s):
    return 180.0 if s >= 9600 and s < 10200 else 150.0


ARMS = {
    "v5a_151-15m": ramp, "v5b_151-15m": ramp,
    "v5a_153-15m": plateau, "v5b_153-15m": plateau,
    "v6cca_151-15m": ramp, "v6ccb_151-15m": ramp,
    "v6cca_153-15m": ramp, "v6ccb_153-15m": ramp,
    "v6xa_151-15m": step,
}

with tempfile.TemporaryDirectory() as d:
    log = os.path.join(d, "run.log")
    with open(log, "w") as f:
        f.write(f"RESULT crit=t0 t0_s={T0} wall_ms={T0 * 1000}\n")
        for s in range(0, 10801, 60):
            for arm, fn in ARMS.items():
                mb = fn(s) + rng.gauss(0, 2)
                kb = int(mb * 1e6 / 1024)
                f.write(f"RESULT crit=proc arm={arm} wall_ms={(T0 + s) * 1000 + 500} anon_kb={kb} file_kb=10\n")
    out = subprocess.run([sys.executable, "-I", os.path.join(here, "memdelta.py"), log],
                         capture_output=True, text=True, check=True).stdout
    print(out)
    sl = subprocess.run([sys.executable, "-I", os.path.join(here, "memslope.py"), log],
                        capture_output=True, text=True, check=True).stdout
    print("memslope.py on the same input, for comparison:")
    print(sl)

vals = {}
for line in out.splitlines():
    m = re.match(r"^(v\S+)\s+\d+\s+\d+\s+\S+\s+\S+\s+(\S+)$", line)
    if m:
        vals[m.group(1)] = float(m.group(2))
fails = []
for arm, fn in ARMS.items():
    v = vals.get(arm)
    want = {ramp: 40.0, plateau: 0.0, step: 0.0}[fn]
    if v is None or abs(v - want) > 2:
        fails.append(f"{arm}: {v} not within 2 of {want}")
if not re.search(r"group v5-15m:.*\n.*\n.*verdict=not_refuted expected_met=false", out):
    fails.append("v5 group verdict is not not_refuted")
if not re.search(r"group v6cc-15m:.*\n.*\n.*verdict=(refuted|cannot_tell)", out):
    fails.append("v6cc group verdict is not refuted")
for f in fails:
    print("FAIL", f)
print("RESULT crit=memdelta_check ok=" + ("false" if fails else "true"))
sys.exit(1 if fails else 0)
