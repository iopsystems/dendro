#!/usr/bin/env python3
"""Check memdelta.py on synthetic run.log input: memdelta_check.py

Writes a run.log (crit=host run_s=10800, one crit=proc sample per 60 s from
0 to 10800 s) with these series:
- plateau: 150 MB with 2 MB noise and planted drops to 107 MB (four
  stretches of 3 to 5 samples, as seen in run 01a2bdd1), two of them inside
  the late window, one inside the early window;
- ramp40, ramp60, ramp250: 150 MB at 0 s plus a planted ramp of that many
  MB/h, 2 MB noise;
- blip: a 150 MB plateau at 180 MB from 9600 s to 10199 s only (10 samples,
  inside the late window but under half of it), then 150 again;
- step: 150 MB, rising 40 MB at 4000 s and staying there;
- short: ramp250 whose samples stop at 8000 s;
- sparse: ramp250 sampled every 120 s (16 samples per window).

Groups and what each must print:
- v5: old ramp250 x2, new plateau x2: gap_rule=met floor_rule=ok
  control=grew verdict=not_refuted expected_met=true;
- v6cc: ramp40 in both builds: gap_rule=failed verdict=refuted (exactly)
  control=did_not_grow;
- v7: old ramp60 and ramp250, new plateau x2: gap_rule=met
  floor_rule=exceeded verdict=cannot_tell;
- v8: old plateau x2, new ramp250 x2 (new grows faster): verdict=refuted;
- v9: old ramp250 and short, new plateau and sparse: "short" and
  "few_samples" for those two, and verdict=none;
- v4: blip and step, old and new (single processes; no verdict expected).
Per-process figures: each plateau within 2 MB/h of 0, each rampN within 2 of
N, blip under 2, step within 2 of 40 / ((9900 - 2100) / 3600); for step,
early_to_mid within 2 of 40 / (4200 / 3600) and mid_to_late within 2 of 0.
An crit=early_exit and a crit=abort line must be echoed. A run with
--late=8000 (the late window would start at 2800 s, before the early window
ends) and a log without crit=host must both exit non-zero.

Then the same checks run against mutated copies of memdelta.py, one rule
disabled in each, and each mutant must fail at least one check. A mutant
that passes means a check that cannot fail; the script then exits non-zero.
memslope.py's output on the same input is printed for comparison.
"""
import os
import random
import re
import subprocess
import sys
import tempfile

here = os.path.dirname(os.path.abspath(__file__))
T0 = 1_700_000_000
DROPS = [(1800, 1980), (4500, 4800), (9300, 9600), (10080, 10380)]


def plateau(s):
    for a, b in DROPS:
        if a <= s < b:
            return 107.0
    return 150.0


def ramp(rate):
    return lambda s: 150.0 + rate * s / 3600


def blip(s):
    return 180.0 if 9600 <= s < 10200 else 150.0


def step(s):
    return 190.0 if s >= 4000 else 150.0


STEP_RATE = 40 / ((9900 - 2100) / 3600)
# arm -> (series, expected filed figure or a reason word, sample period, last sample)
ARMS = {
    "v5a_151-15m": (ramp(250), 250, 60, 10800), "v5b_151-15m": (ramp(250), 250, 60, 10800),
    "v5a_153-15m": (plateau, 0, 60, 10800), "v5b_153-15m": (plateau, 0, 60, 10800),
    "v6cca_151-15m": (ramp(40), 40, 60, 10800), "v6ccb_151-15m": (ramp(40), 40, 60, 10800),
    "v6cca_153-15m": (ramp(40), 40, 60, 10800), "v6ccb_153-15m": (ramp(40), 40, 60, 10800),
    "v7a_151-15m": (ramp(60), 60, 60, 10800), "v7b_151-15m": (ramp(250), 250, 60, 10800),
    "v7a_153-15m": (plateau, 0, 60, 10800), "v7b_153-15m": (plateau, 0, 60, 10800),
    "v8a_151-15m": (plateau, 0, 60, 10800), "v8b_151-15m": (plateau, 0, 60, 10800),
    "v8a_153-15m": (ramp(250), 250, 60, 10800), "v8b_153-15m": (ramp(250), 250, 60, 10800),
    "v9a_151-15m": (ramp(250), 250, 60, 10800), "v9b_151-15m": (ramp(250), "short", 60, 8000),
    "v9a_153-15m": (plateau, 0, 60, 10800), "v9b_153-15m": (ramp(250), "few_samples", 120, 10800),
    "v4a_151-15m": (blip, 0, 60, 10800), "v4a_153-15m": (step, STEP_RATE, 60, 10800),
}
GROUPS = {
    "v5": r"gap_rule=met floor_rule=ok control=grew verdict=not_refuted expected_met=true",
    "v6cc": r"gap_rule=failed floor_rule=\S+ control=did_not_grow verdict=refuted ",
    "v7": r"gap_rule=met floor_rule=exceeded control=grew verdict=cannot_tell ",
    "v8": r"gap_rule=failed floor_rule=\S+ control=did_not_grow verdict=refuted ",
    "v9": r"verdict=none reason=fewer_than_two_processes_with_a_figure:151,153",
}
MUTANTS = {
    "gap rule off": ('if gap_rule == "failed":', "if False:"),
    "floor rule off": ('elif floor_rule == "exceeded":', "elif False:"),
    "floor rule before gap rule (the old precedence)": (
        'if gap_rule == "failed":\n            verdict = "refuted"\n        elif floor_rule == "exceeded":\n'
        '            verdict = "cannot_tell"',
        'if floor_rule == "exceeded":\n            verdict = "cannot_tell"\n        elif gap_rule == "failed":\n'
        '            verdict = "refuted"'),
    "short check off": ("if pts[-1][0] < run_s - short_s:", "if False:"),
    "minimum sample count off": ("MIN_N = 28", "MIN_N = 1"),
    "two-process rule off": ("if len(builds[b]) < 2]", "if len(builds[b]) < 1]"),
    "control check off": ("all(v >= 50 for _, v in builds[old])", "True"),
    "echo of early_exit/abort off": ('elif line.startswith(("RESULT crit=early_exit ", "RESULT crit=abort ")):',
                                     'elif line.startswith("RESULT crit=never "):'),
    "median as mean": ("me, ml = statistics.median(e), statistics.median(l)",
                       "me, ml = statistics.mean(e), statistics.mean(l)"),
}


def write_log(path, host=True):
    rng = random.Random(7)
    with open(path, "w") as f:
        if host:
            f.write("RESULT crit=host set=1 plan=15m:xfs host=synthetic run_s=10800\n")
        f.write(f"RESULT crit=t0 t0_s={T0} wall_ms={T0 * 1000}\n")
        for s in range(0, 10801, 60):
            for arm, (fn, _, period, last) in ARMS.items():
                if s % period or s > last:
                    continue
                kb = int((fn(s) + rng.gauss(0, 2)) * 1e6 / 1024)
                f.write(f"RESULT crit=proc arm={arm} wall_ms={(T0 + s) * 1000 + 500} anon_kb={kb} file_kb=10\n")
            if s == 8040:
                f.write("RESULT crit=early_exit arm=v9b_151-15m exit=135 at_s=8040\n")
        f.write("RESULT crit=abort reason=memavail at_s=10801 avail_kb=1 min_kb=2\n")


def run(script, *args):
    return subprocess.run([sys.executable, "-I", script, *args], capture_output=True, text=True)


def check(script, log, nohost):
    fails = []
    r = run(script, log)
    if r.returncode != 0:
        return [f"exit {r.returncode}: {r.stderr.strip()[-200:]}"], r.stdout
    out = r.stdout
    filed = out.split("outside the filed statistic")[0]
    for arm, (_, want, _, _) in ARMS.items():
        m = re.search(rf"^{re.escape(arm)}\s+(.*)$", filed, re.M)
        if not m:
            fails.append(f"{arm}: no line")
        elif isinstance(want, str):
            if not m.group(1).startswith(want):
                fails.append(f"{arm}: {m.group(1)!r} is not {want}")
        else:
            v = m.group(1).split()
            if len(v) != 5 or abs(float(v[4]) - want) > 2:
                fails.append(f"{arm}: {m.group(1)!r} not within 2 of {want:.1f}")
    m = re.search(r"^v4a_153-15m\s+\S+\s+\S+\s+\S+\s+(\S+)\s+(\S+)$", out.split("outside the filed")[1], re.M)
    if not m or abs(float(m.group(1)) - 40 / (4200 / 3600)) > 2 or abs(float(m.group(2))) > 2:
        fails.append(f"step segment rates wrong: {m.groups() if m else None}")
    for g, pat in GROUPS.items():
        if not re.search(rf"^group {g}-15m:.*\n(  .*\n)*?  .*{pat}", out, re.M):
            fails.append(f"group {g}: no line matching {pat!r}")
    for pat in ("RESULT crit=early_exit arm=v9b_151-15m", "RESULT crit=abort reason=memavail"):
        if pat not in out:
            fails.append(f"not echoed: {pat}")
    if run(script, "--late=8000", log).returncode == 0:
        fails.append("--late=8000 (late window before early ends) did not exit non-zero")
    if run(script, nohost).returncode == 0:
        fails.append("log without crit=host did not exit non-zero")
    return fails, out


real = os.path.join(here, "memdelta.py")
src = open(real).read()
bad = []
with tempfile.TemporaryDirectory() as d:
    log, nohost = os.path.join(d, "run.log"), os.path.join(d, "nohost.log")
    write_log(log)
    write_log(nohost, host=False)
    fails, out = check(real, log, nohost)
    print(out)
    print("memslope.py on the same input, for comparison:")
    print(run(os.path.join(here, "memslope.py"), log).stdout)
    for f in fails:
        print("FAIL", f)
    for name, (a, b) in MUTANTS.items():
        if src.count(a) != 1:
            bad.append(f"mutant {name}: pattern found {src.count(a)} times")
            continue
        mp = os.path.join(d, "memdelta_mutant.py")
        open(mp, "w").write(src.replace(a, b))
        mf, _ = check(mp, log, nohost)
        print(f"mutant {name!r}: {len(mf)} check(s) failed" + (f", first: {mf[0]}" if mf else ""))
        if not mf:
            bad.append(f"mutant {name}: every check passed")
for b in bad:
    print("FAIL", b)
ok = not fails and not bad
print("RESULT crit=memdelta_check ok=" + str(ok).lower())
sys.exit(0 if ok else 1)
