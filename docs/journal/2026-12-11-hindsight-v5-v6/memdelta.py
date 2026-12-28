#!/usr/bin/env python3
"""Median-difference memory growth: memdelta.py [--early=A:B] [--late=S] <run.log>

From run.sh's crit=t0 and crit=proc lines, for each arm: the median RssAnon
over the samples in the late window (the last S seconds of the arm's
samples, default 1800) minus the median over the early window (A to B
seconds from t0, default 1200:3000), divided by the time between the two
windows' centres, in MB/h (1 MB = 10^6 bytes; RssAnon is kB of 1024 bytes).
The early centre is (A + B) / 2; the late centre is the arm's last sample
time minus S / 2. A drop or a plateau inside either window moves a median
only when it covers half the window's samples, which a least-squares slope
does not allow for.

The same statistic is printed for the crit=heap fields (glibc malloc_stats
through gdb, every 600 s: in use and system bytes) and the crit=smaps
Private_Dirty sums, when run.log has them, over the same windows. Those
have one sample per 600 s, so each window holds three or four.

Arms named <type><a|b>_<build>-<lookback> (v5a_151-15m, v6ccb_153-15m) are
also grouped: for each type and lookback, the processes of each build, the
largest difference between two processes of one build (the in-run floor),
and the difference between the builds' means. With exactly two builds,
the first is the one whose name sorts first. It then applies the filed
criterion: an arm type is refuted if any process of the later-sorting build
is not at least 30 MB/h below every process of the earlier-sorting build,
or if the floor exceeds the difference between the builds' means ("cannot
tell").

crit=churn lines (jobs_max, forks) are printed as differences per interval.
Text only.
"""
import re
import statistics
import sys


def kv(line):
    return dict(re.findall(r"(\w+)=(\S+)", line))


def delta(pts, early, late_s):
    """(MB/h, early median, late median, n early, n late) or None."""
    if not pts:
        return None
    a, b = early
    last = pts[-1][0]
    e = [v for t, v in pts if a <= t <= b]
    l = [v for t, v in pts if t >= last - late_s]
    if not e or not l:
        return None
    ce, cl = (a + b) / 2, last - late_s / 2
    if cl <= ce:
        return None
    me, ml = statistics.median(e), statistics.median(l)
    return (ml - me) / ((cl - ce) / 3600), me, ml, len(e), len(l)


ARM = re.compile(r"^(v\d[a-z0-9]*?)([ab])_(\w+)-(\w+)$")


def main():
    args = sys.argv[1:]
    early, late_s = (1200, 3000), 1800
    while args and args[0].startswith("--"):
        k, v = args.pop(0).split("=", 1)
        if k == "--early":
            a, b = v.split(":")
            early = (int(a), int(b))
        elif k == "--late":
            late_s = int(v)
        else:
            sys.exit(f"unknown option {k}")
    t0 = None
    anon = {}
    extra = {}  # (field, arm) -> [(s, MB)]
    churn = []
    for line in open(args[0], errors="replace"):
        if line.startswith("RESULT crit=t0 "):
            t0 = int(kv(line)["wall_ms"]) / 1000
        elif line.startswith("RESULT crit=proc "):
            d = kv(line)
            if t0 is None or not d.get("anon_kb"):
                continue
            s = int(d["wall_ms"]) / 1000 - t0
            anon.setdefault(d["arm"], []).append((s, int(d["anon_kb"]) * 1024 / 1e6))
        elif line.startswith("RESULT crit=heap "):
            d = kv(line)
            for f in ("inuse_b", "sys_b"):
                if d.get(f, "none").isdigit():
                    extra.setdefault((f, d["arm"]), []).append((int(d["at_s"]), int(d[f]) / 1e6))
        elif line.startswith("RESULT crit=smaps "):
            d = kv(line)
            for f in ("heap_pd_kb", "anon_pd_kb"):
                if d.get(f, "").isdigit():
                    extra.setdefault((f, d["arm"]), []).append((int(d["at_s"]), int(d[f]) * 1024 / 1e6))
        elif line.startswith("RESULT crit=churn "):
            churn.append(kv(line))
    print(f"t0={t0} early_s={early[0]}:{early[1]} late_s={late_s}")
    print("arm              n_early n_late  early_med_MB  late_med_MB  delta_MB/h")
    stat = {}
    for arm in sorted(anon):
        r = delta(anon[arm], early, late_s)
        if r is None:
            print(f"{arm:16s} no samples in a window")
            continue
        stat[arm] = r[0]
        print(f"{arm:16s} {r[3]:7d} {r[4]:6d} {r[1]:13.1f} {r[2]:12.1f} {r[0]:11.1f}")
    if extra:
        print("field        arm              n_early n_late  early_med_MB  late_med_MB  delta_MB/h")
        for f, arm in sorted(extra):
            r = delta(extra[(f, arm)], early, late_s)
            if r is None:
                print(f"{f:12s} {arm:16s} no samples in a window")
                continue
            print(f"{f:12s} {arm:16s} {r[3]:7d} {r[4]:6d} {r[1]:13.1f} {r[2]:12.1f} {r[0]:11.1f}")
    groups = {}
    for arm, v in stat.items():
        m = ARM.match(arm)
        if m:
            typ, rep, build, lb = m.groups()
            groups.setdefault((typ, lb), {}).setdefault(build, []).append((rep, v))
    for (typ, lb), builds in sorted(groups.items()):
        names = sorted(builds)
        print(f"group {typ}-{lb}: " + "  ".join(
            f"{b}: " + " ".join(f"{r}={v:.1f}" for r, v in sorted(builds[b])) for b in names))
        floor = max((max(v for _, v in builds[b]) - min(v for _, v in builds[b])) for b in names)
        print(f"  floor_MB/h={floor:.1f} (largest within-build difference)")
        if len(names) != 2:
            continue
        old, new = names
        mo = statistics.mean(v for _, v in builds[old])
        mn = statistics.mean(v for _, v in builds[new])
        gap = min(v for _, v in builds[old]) - max(v for _, v in builds[new])
        diff = mo - mn
        verdict = "not_refuted"
        if gap < 30:
            verdict = "refuted"
        if floor > diff:
            verdict = "cannot_tell"
        exp = all(v < 10 for _, v in builds[new]) and all(v > 50 for _, v in builds[old])
        print(f"  mean_{old}={mo:.1f} mean_{new}={mn:.1f} between_builds_MB/h={diff:.1f}"
              f" min_{old}_minus_max_{new}={gap:.1f} verdict={verdict} expected_met={str(exp).lower()}")
    if churn:
        print("churn at_s  jobs_max  d_jobs  forks_d  (differences from the previous line)")
        prev = None
        for d in churn:
            if prev is None:
                print(f"{int(d['at_s']):10d} {int(d['jobs_max']):9d}       -        -")
            else:
                print(f"{int(d['at_s']):10d} {int(d['jobs_max']):9d} {int(d['jobs_max']) - int(prev['jobs_max']):7d}"
                      f" {int(d['forks']) - int(prev['forks']):8d}")
            prev = d


main()
