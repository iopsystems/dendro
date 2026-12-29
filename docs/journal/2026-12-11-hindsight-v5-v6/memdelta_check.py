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
- short: ramp250 whose samples stop at 9600 s (between run_s - 2000 and
  run_s - 60);
- sparse: ramp250 sampled every 120 s (16 samples per window);
- ramp20, ramp25, ramp50: as ramp40;
- nomid: ramp60 with no sample from 5400 to 7200 s;
- lastwin: no noise, 150 MB stepping to 250 MB at 9900 s, last sample at
  10740 s. The late window from the last sample (8940-10740 s) holds 16
  samples at 150 and 15 at 250, so its median is 150 and the figure 0; a
  late window from run_s (9000-10800 s) holds 15 of each and gives about
  23 MB/h.

Groups and what each must print:
- v5: old ramp250 x2, new plateau x2: gap_rule=met floor_rule=ok
  control_over_50=true verdict=not_refuted expected_met=true;
- v6cc: ramp40 in both builds: gap_rule=failed verdict=refuted (exactly)
  control_over_50=false;
- v7: old ramp60 and ramp250, new plateau x2: gap_rule=met
  floor_rule=exceeded verdict=cannot_tell;
- v8: old plateau x2, new ramp250 x2 (new grows faster): verdict=refuted;
- v9: old ramp250 and short, new plateau and sparse: "short" and
  "few_samples" for those two, and verdict=none;
- v2: old ramp50 x2, new ramp25 x2 (gap about 25): gap_rule=failed
  verdict=refuted;
- v1: old ramp250 x2, new ramp20 x2: verdict=not_refuted
  expected_met=false;
- v4: blip and step, old and new (single processes; no verdict expected);
- v3: nomid and lastwin, single processes: nomid gets "no middle sample".
Per-process figures: each plateau within 2 MB/h of 0, each rampN within
2 or 2% of N, whichever is larger (the early window's 30 samples have their
median 30 s before the window's centre, which adds about 1 MB/h at N=250), blip under 2, step within 2 of 40 / ((9900 - 2100) / 3600); for step,
early_to_mid within 2 of 40 / (4200 / 3600) and mid_to_late within 2 of 0.
The log has one crit=early_exit line, for v3a_151 (v3 has one build, so
no verdict either way), which must be echoed.
Other logs, each from the same samples:
- messy: every crit=proc line in reverse order and the sparse process's
  lines each written twice; it must print the same per-process figures and
  verdicts (sort by wall_ms, and count a repeated wall_ms once);
- exit5: an added crit=early_exit for v5a_153; v5 must print verdict=none
  reason=early_exit_or_abort, and v1 must still print its verdict;
- abort: an added crit=abort with no arm; it must be echoed, and every
  group with two builds must print verdict=none;
- two crit=host lines, two crit=t0 lines, no crit=host, and --late=8000 (the
  late window would start at 2800 s, before the early window ends): each
  must exit non-zero.
control_over_50 must be printed on its own line, outside the verdict line.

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
NOISELESS = {"v3b_151-15m"}


def nomid(s):
    return None if 5400 <= s <= 7200 else ramp(60)(s)


def lastwin(s):
    return 250.0 if s >= 9900 else 150.0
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
    "v9a_151-15m": (ramp(250), 250, 60, 10800), "v9b_151-15m": (ramp(250), "short", 60, 9600),
    "v9a_153-15m": (plateau, 0, 60, 10800), "v9b_153-15m": (ramp(250), "few_samples", 120, 10800),
    "v4a_151-15m": (blip, 0, 60, 10800), "v4a_153-15m": (step, STEP_RATE, 60, 10800),
    "v2a_151-15m": (ramp(50), 50, 60, 10800), "v2b_151-15m": (ramp(50), 50, 60, 10800),
    "v2a_153-15m": (ramp(25), 25, 60, 10800), "v2b_153-15m": (ramp(25), 25, 60, 10800),
    "v1a_151-15m": (ramp(250), 250, 60, 10800), "v1b_151-15m": (ramp(250), 250, 60, 10800),
    "v1a_153-15m": (ramp(20), 20, 60, 10800), "v1b_153-15m": (ramp(20), 20, 60, 10800),
    "v3a_151-15m": (nomid, 60, 60, 10800), "v3b_151-15m": (lastwin, 0, 60, 10740),
}
GROUPS = {
    "v5": r"gap_rule=met floor_rule=ok verdict=not_refuted expected_met=true$",
    "v6cc": r"gap_rule=failed floor_rule=\S+ verdict=refuted expected_met=false$",
    "v7": r"gap_rule=met floor_rule=exceeded verdict=cannot_tell expected_met=true$",
    "v8": r"gap_rule=failed floor_rule=\S+ verdict=refuted expected_met=false$",
    "v9": r"verdict=none reason=fewer_than_two_processes_with_a_figure:151,153$",
    "v2": r"gap_rule=failed floor_rule=ok verdict=refuted expected_met=false$",
    "v1": r"gap_rule=met floor_rule=ok verdict=not_refuted expected_met=false$",
}
# control_over_50 per group, printed on its own line
OVER50 = {"v5": "true", "v6cc": "false", "v7": "true", "v8": "false", "v2": "false", "v1": "true"}
HALTED = "verdict=none reason=early_exit_or_abort$"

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
    "control_over_50 check off": ("all(v >= 50 for _, v in builds[old])", "True"),
    "echo of early_exit/abort off": ('elif line.startswith(("RESULT crit=early_exit ", "RESULT crit=abort ")):',
                                     'elif line.startswith("RESULT crit=never "):'),
    "gap threshold 30 to 20": ("gap >= 30", "gap >= 20"),
    "short_s 60 to 2000": ("min_n, short_s=60)", "min_n, short_s=2000)"),
    "expected-new limit 10 to 30": ("v < 10 for", "v < 30 for"),
    "late window from run_s": ("l = window(pts, last - late_s, last)",
                               "l = window(pts, run_s - late_s, run_s)"),
    "sort by wall_ms off": ("series[k] = sorted(dict(series[k]).items())",
                            "series[k] = list(dict(series[k]).items())"),
    "duplicate wall_ms counted": ("series[k] = sorted(dict(series[k]).items())",
                                  "series[k] = sorted(series[k])"),
    "repeated crit=host/t0 allowed": ("if n_host > 1 or n_t0 > 1:", "if False:"),
    "verdict on early_exit/abort": ('if typ in halted or "*" in halted:', "if False:"),
    "empty middle window not handled": ("        if not mid:\n", "        if False:\n"),
    "median as mean": ("me, ml = statistics.median(e), statistics.median(l)",
                       "me, ml = statistics.mean(e), statistics.mean(l)"),
}


HOST = "RESULT crit=host set=1 plan=15m:xfs host=synthetic run_s=10800\n"
TZERO = f"RESULT crit=t0 t0_s={T0} wall_ms={T0 * 1000}\n"


def write_log(path, host=1, t0=1, messy=False, extra=()):
    rng = random.Random(7)
    procs = []
    for s in range(0, 10801, 60):
        for arm, (fn, _, period, last) in ARMS.items():
            if s % period or s > last or fn(s) is None:
                continue
            noise = 0 if arm in NOISELESS else rng.gauss(0, 2)
            kb = int((fn(s) + noise) * 1e6 / 1024)
            line = f"RESULT crit=proc arm={arm} wall_ms={(T0 + s) * 1000 + 500} anon_kb={kb} file_kb=10\n"
            procs.append(line)
            if messy and arm == "v9b_153-15m":
                procs.append(line)
    if messy:
        procs.reverse()
    with open(path, "w") as f:
        f.write(HOST * host + TZERO * t0)
        f.writelines(procs)
        f.write("RESULT crit=early_exit arm=v3a_151-15m exit=135 at_s=10801\n")
        f.writelines(extra)


def run(script, *args):
    return subprocess.run([sys.executable, "-I", script, *args], capture_output=True, text=True)


def group_line(out, g):
    """The lines printed under 'group <g>-15m:', joined."""
    m = re.search(rf"^group {g}-15m:.*\n((?:  .*\n)*)", out, re.M)
    return m.group(1) if m else ""


def figures(script, log):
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
            tol = max(2, 0.02 * want)
            if len(v) != 5 or abs(float(v[4]) - want) > tol:
                fails.append(f"{arm}: {m.group(1)!r} not within {tol:.0f} of {want:.1f}")
    seg = out.split("outside the filed")[1]
    m = re.search(r"^v4a_153-15m\s+\S+\s+\S+\s+\S+\s+(\S+)\s+(\S+)$", seg, re.M)
    if not m or abs(float(m.group(1)) - 40 / (4200 / 3600)) > 2 or abs(float(m.group(2))) > 2:
        fails.append(f"step segment rates wrong: {m.groups() if m else None}")
    if not re.search(r"^v3a_151-15m .*no middle sample", seg, re.M):
        fails.append("nomid: no 'no middle sample' line")
    return fails, out


def check(script, logs):
    fails, out = figures(script, logs["main"])
    if fails and fails[0].startswith("exit"):
        return fails, out
    for g, pat in GROUPS.items():
        lines = group_line(out, g).splitlines()
        if not any(re.search(pat, l) for l in lines):
            fails.append(f"group {g}: no line matching {pat!r}")
        if any("control" in l for l in lines if "verdict=" in l):
            fails.append(f"group {g}: control field on the verdict line")
        if g in OVER50 and f"  not filed, added after the run was designed: control_over_50={OVER50[g]}" not in lines:
            fails.append(f"group {g}: no control_over_50={OVER50[g]} line")
    if "RESULT crit=early_exit arm=v3a_151-15m" not in out:
        fails.append("not echoed: crit=early_exit")
    mf, mout = figures(script, logs["messy"])
    fails += [f"messy log: {f}" for f in mf]
    if not mf:
        strip = lambda o: [l for l in o.splitlines() if not l.startswith("RESULT ")]
        if strip(mout) != strip(out):
            fails.append("messy log: output differs from the ordered log")
    r = run(script, logs["exit5"])
    if not re.search(HALTED, group_line(r.stdout, "v5"), re.M):
        fails.append("exit5 log: v5 verdict not withheld")
    if not re.search(GROUPS["v1"], group_line(r.stdout, "v1"), re.M):
        fails.append("exit5 log: v1 verdict withheld too")
    r = run(script, logs["abort"])
    if "RESULT crit=abort reason=memavail" not in r.stdout:
        fails.append("not echoed: crit=abort")
    for g in OVER50:
        if not re.search(HALTED, group_line(r.stdout, g), re.M):
            fails.append(f"abort log: {g} verdict not withheld")
    for name in ("two_host", "two_t0", "nohost"):
        if run(script, logs[name]).returncode == 0:
            fails.append(f"{name} log did not exit non-zero")
    if run(script, "--late=8000", logs["main"]).returncode == 0:
        fails.append("--late=8000 (late window before early ends) did not exit non-zero")
    return fails, out


real = os.path.join(here, "memdelta.py")
src = open(real).read()
bad = []
with tempfile.TemporaryDirectory() as d:
    logs = {k: os.path.join(d, k + ".log") for k in
            ("main", "messy", "exit5", "abort", "two_host", "two_t0", "nohost")}
    write_log(logs["main"])
    write_log(logs["messy"], messy=True)
    write_log(logs["exit5"], extra=["RESULT crit=early_exit arm=v5a_153-15m exit=1 at_s=10000\n"])
    write_log(logs["abort"], extra=["RESULT crit=abort reason=memavail at_s=10801 avail_kb=1 min_kb=2\n"])
    write_log(logs["two_host"], host=2)
    write_log(logs["two_t0"], t0=2)
    write_log(logs["nohost"], host=0)
    log = logs["main"]
    fails, out = check(real, logs)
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
        mf, _ = check(mp, logs)
        print(f"mutant {name!r}: {len(mf)} check(s) failed" + (f", first: {mf[0]}" if mf else ""))
        if not mf:
            bad.append(f"mutant {name}: every check passed")
for b in bad:
    print("FAIL", b)
ok = not fails and not bad
print("RESULT crit=memdelta_check ok=" + str(ok).lower())
sys.exit(0 if ok else 1)
