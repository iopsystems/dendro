#!/usr/bin/env python3
"""Median-difference memory growth: memdelta.py [--early=A:B] [--late=S] <run.log>

The filed statistic, from run.sh's crit=host, crit=t0 and crit=proc lines,
for each process: the median RssAnon over the late window minus the median
over the early window, divided by the time between the two windows'
centres, in MB/h (1 MB = 10^6 bytes; RssAnon is kB of 1024 bytes). The
early window is A to B seconds from t0 (default 1200:3000); the late window
is the process's last sample time minus S to its last sample (S default
1800). The centres are (A + B) / 2 and last - S / 2. run_s, read from
crit=host, is used only for the checks below. A drop
or a plateau inside either window moves a median only when it covers half
the window's samples, which a least-squares slope does not allow for.

Checks, each printed:
- every crit=early_exit and crit=abort line is printed as it is, and an arm
  type named in one (or every arm type, for a crit=abort with no arm) gets
  "verdict=none" in place of a verdict;
- no crit=host run_s, more than one crit=host or crit=t0 line, or a late
  window (run_s - S) that starts before the early window ends: the script
  exits non-zero and prints no figure;
- samples of each process are sorted by wall_ms and a repeated wall_ms is
  counted once;
- a process whose last sample is before run_s - 60 is printed "short" with
  no figure;
- a window with fewer than 28 samples gives "few_samples" and no figure;
- an arm's verdict is printed only when each of its two builds has two
  processes with a figure ("verdict=none" with the reason otherwise).

Arms named <type><a|b>_<build>-<lookback> (v5a_151-15m, v6ccb_153-15m) are
grouped: for each type and lookback, the processes of each build, the
largest difference between two processes of one build (the in-run floor),
and the difference between the builds' means. The earlier-sorting build is
the old one. Two rules, printed as separate fields:
- gap_rule: met when every old-build process is at least 30 MB/h above
  every new-build process (min old minus max new >= 30), else failed;
- floor_rule: ok when the floor is no larger than the between-build
  difference of means, else exceeded.
verdict=refuted when gap_rule failed; cannot_tell when gap_rule met and
floor_rule exceeded; not_refuted otherwise. expected_met (each new process
under 10 MB/h and each old process above 50) is printed separately.

Outside the filed statistic and the filed verdict, on a line of its own:
control_over_50=true when every old-build process is at least 50 MB/h, else
false. This rule was added after the run was designed and does not qualify
the verdict. Also outside the filed statistic (added before the run's data
were read): for each process the median over 5400-7200 s and the two
segment rates, early to middle and middle to late, in MB/h between window
centres. A process with no sample in the middle window gets no middle
figure.

The same filed statistic is printed for the crit=heap fields and the
crit=smaps Private_Dirty sums when run.log has them (one sample per 600 s,
so no minimum sample count). crit=churn lines (jobs_max, forks) are printed
as differences per interval. Text only.
"""
import re
import statistics
import sys

MIN_N = 28
MID = (5400, 7200)


def kv(line):
    return dict(re.findall(r"(\w+)=(\S+)", line))


def window(pts, a, b):
    return [v for t, v in pts if a <= t <= b]


def delta(pts, early, late_s, run_s, min_n, short_s=60):
    """(MB/h, early median, late median, n early, n late) or a reason string."""
    if not pts:
        return "no_samples"
    if pts[-1][0] < run_s - short_s:
        return f"short last_s={pts[-1][0]:.0f}"
    last = pts[-1][0]
    e = window(pts, *early)
    l = window(pts, last - late_s, last)
    if len(e) < min_n or len(l) < min_n:
        return f"few_samples n_early={len(e)} n_late={len(l)}"
    ce, cl = (early[0] + early[1]) / 2, last - late_s / 2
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
    t0 = run_s = None
    n_host = n_t0 = 0
    halted = set()  # arm types with a crit=early_exit; "*" for a crit=abort with no arm
    anon = {}
    extra = {}  # (field, arm) -> [(s, MB)]
    churn = []
    for line in open(args[0], errors="replace"):
        if line.startswith("RESULT crit=host "):
            n_host += 1
            run_s = int(kv(line)["run_s"])
            print(line.rstrip())
        elif line.startswith("RESULT crit=t0 "):
            n_t0 += 1
            t0 = int(kv(line)["wall_ms"]) / 1000
        elif line.startswith(("RESULT crit=early_exit ", "RESULT crit=abort ")):
            print(line.rstrip())
            m = ARM.match(kv(line).get("arm", ""))
            halted.add(m.group(1) if m else "*")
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
    for series in (anon, extra):
        for k in series:
            series[k] = sorted(dict(series[k]).items())
    if n_host > 1 or n_t0 > 1:
        print(f"RESULT crit=memdelta ok=false reason=crit_host_{n_host}_crit_t0_{n_t0}")
        sys.exit(2)
    if run_s is None:
        print("RESULT crit=memdelta ok=false reason=no_run_s")
        sys.exit(2)
    late_a = run_s - late_s
    if late_a < early[1]:
        print(f"RESULT crit=memdelta ok=false reason=late_window_starts_{late_a}_before_early_ends_{early[1]}")
        sys.exit(2)
    print(f"t0={t0} run_s={run_s} early_s={early[0]}:{early[1]} late_s=last-{late_s}:last min_n={MIN_N}")
    print("arm              n_early n_late  early_med_MB  late_med_MB  delta_MB/h")
    stat = {}
    for arm in sorted(anon):
        r = delta(anon[arm], early, late_s, run_s, MIN_N)
        if isinstance(r, str):
            print(f"{arm:16s} {r}")
            continue
        stat[arm] = r[0]
        print(f"{arm:16s} {r[3]:7d} {r[4]:6d} {r[1]:13.1f} {r[2]:12.1f} {r[0]:11.1f}")
    print("outside the filed statistic: medians over the early, middle "
          f"({MID[0]}-{MID[1]} s) and late windows, and the segment rates between their centres")
    print("arm              early_MB  mid_MB  late_MB  early_to_mid_MB/h  mid_to_late_MB/h")
    ce, cm = (early[0] + early[1]) / 2, (MID[0] + MID[1]) / 2
    for arm in sorted(stat):
        pts = anon[arm]
        last = pts[-1][0]
        cl = last - late_s / 2
        me = statistics.median(window(pts, *early))
        ml = statistics.median(window(pts, last - late_s, last))
        mid = window(pts, *MID)
        if not mid:
            print(f"{arm:16s} {me:8.1f}       - {ml:8.1f}                  -                 -  (no middle sample)")
            continue
        mm = statistics.median(mid)
        print(f"{arm:16s} {me:8.1f} {mm:7.1f} {ml:8.1f} {(mm - me) / ((cm - ce) / 3600):18.1f}"
              f" {(ml - mm) / ((cl - cm) / 3600):17.1f}")
    if extra:
        print("field        arm              n_early n_late  early_med_MB  late_med_MB  delta_MB/h")
        for f, arm in sorted(extra):
            r = delta(extra[(f, arm)], early, late_s, run_s, 1, short_s=660)
            if isinstance(r, str):
                print(f"{f:12s} {arm:16s} {r}")
                continue
            print(f"{f:12s} {arm:16s} {r[3]:7d} {r[4]:6d} {r[1]:13.1f} {r[2]:12.1f} {r[0]:11.1f}")
    groups = {}
    for arm in anon:
        m = ARM.match(arm)
        if m:
            typ, rep, build, lb = m.groups()
            groups.setdefault((typ, lb), {}).setdefault(build, [])
            if arm in stat:
                groups[(typ, lb)][build].append((rep, stat[arm]))
    for (typ, lb), builds in sorted(groups.items()):
        names = sorted(builds)
        print(f"group {typ}-{lb}: " + "  ".join(
            f"{b}: " + " ".join(f"{r}={v:.1f}" for r, v in sorted(builds[b])) for b in names))
        if len(names) != 2:
            print(f"  verdict=none reason=builds_{len(names)}")
            continue
        if typ in halted or "*" in halted:
            print("  verdict=none reason=early_exit_or_abort")
            continue
        few = [b for b in names if len(builds[b]) < 2]
        if few:
            print("  verdict=none reason=fewer_than_two_processes_with_a_figure:" + ",".join(few))
            continue
        old, new = names
        floors = {b: max(v for _, v in builds[b]) - min(v for _, v in builds[b]) for b in names}
        floor = max(floors.values())
        mo = statistics.mean(v for _, v in builds[old])
        mn = statistics.mean(v for _, v in builds[new])
        gap = min(v for _, v in builds[old]) - max(v for _, v in builds[new])
        diff = mo - mn
        gap_rule = "met" if gap >= 30 else "failed"
        floor_rule = "ok" if floor <= diff else "exceeded"
        if gap_rule == "failed":
            verdict = "refuted"
        elif floor_rule == "exceeded":
            verdict = "cannot_tell"
        else:
            verdict = "not_refuted"
        over50 = all(v >= 50 for _, v in builds[old])
        exp = all(v < 10 for _, v in builds[new]) and all(v > 50 for _, v in builds[old])
        print("  " + " ".join(f"floor_{b}_MB/h={floors[b]:.1f}" for b in names)
              + f" floor_MB/h={floor:.1f} (one pair per build, one run)")
        print(f"  mean_{old}={mo:.1f} mean_{new}={mn:.1f} between_builds_MB/h={diff:.1f}"
              f" min_{old}_minus_max_{new}={gap:.1f} gap_rule={gap_rule} floor_rule={floor_rule}"
              f" verdict={verdict} expected_met={str(exp).lower()}")
        print(f"  not filed, added after the run was designed: control_over_50={str(over50).lower()}")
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
