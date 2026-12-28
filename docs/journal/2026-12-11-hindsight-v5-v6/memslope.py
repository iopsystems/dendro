#!/usr/bin/env python3
"""Per-process anonymous-memory slope: memslope.py [--from=S] [--to=E] <run.log> [probe.log]

From run.sh's crit=t0 and crit=proc lines (one per arm every 60 s), for each
arm: the least-squares slope of RssAnon against time over the samples taken
at or after S seconds from t0 (default 1200, 20 minutes) and at or before E
seconds (default: no limit), in MB/h with
1 MB = 10^6 bytes (RssAnon is kB of 1024 bytes); the sample count and span;
RssAnon at the first and last kept samples and their difference over the
span; and the same slope for RssFile. With probe.log (memprobe.sh), also
MemAvailable and AnonPages at each probe sample, against the probe's own
clock (it starts a few seconds before t0). Text only.
"""
import re
import sys


def kv(line):
    return dict(re.findall(r"(\w+)=(\S+)", line))


def slope(pts):
    n = len(pts)
    if n < 2:
        return float("nan")
    mx = sum(t for t, _ in pts) / n
    my = sum(v for _, v in pts) / n
    sxx = sum((t - mx) ** 2 for t, _ in pts)
    sxy = sum((t - mx) * (v - my) for t, v in pts)
    return sxy / sxx


def main():
    args = sys.argv[1:]
    frm, to = 1200, float("inf")
    while args and args[0].startswith("--"):
        k, v = args.pop(0).split("=", 1)
        if k == "--from":
            frm = int(v)
        elif k == "--to":
            to = int(v)
        else:
            sys.exit(f"unknown option {k}")
    run = args[0]
    t0 = None
    anon, filec = {}, {}
    for line in open(run, errors="replace"):
        if line.startswith("RESULT crit=t0 "):
            t0 = int(kv(line)["wall_ms"]) / 1000
        elif line.startswith("RESULT crit=proc "):
            d = kv(line)
            if t0 is None or "anon_kb" not in d or not d["anon_kb"]:
                continue
            s = int(d["wall_ms"]) / 1000 - t0
            anon.setdefault(d["arm"], []).append((s, int(d["anon_kb"]) * 1024 / 1e6))
            filec.setdefault(d["arm"], []).append((s, int(d["file_kb"]) * 1024 / 1e6))
    print(f"t0={t0} from_s={frm} to_s={to}")
    print("arm           n  span_s  anon_first_MB  anon_last_MB  delta_MB  anon_slope_MB/h  file_slope_MB/h")
    for arm in sorted(anon, key=lambda a: (a.split("-")[-1], a)):
        a = [p for p in anon[arm] if frm <= p[0] <= to]
        f = [p for p in filec[arm] if frm <= p[0] <= to]
        if not a:
            print(f"{arm:12s} no samples after {frm}")
            continue
        span = a[-1][0] - a[0][0]
        print(f"{arm:12s} {len(a):3d} {span:7.0f} {a[0][1]:14.1f} {a[-1][1]:13.1f} {a[-1][1]-a[0][1]:9.1f}"
              f" {slope(a)*3600:16.1f} {slope(f)*3600:16.1f}")
    if len(args) > 1:
        print("probe at_s  MemAvailable_GB  AnonPages_GB  Shmem_MB")
        for line in open(args[1], errors="replace"):
            if line.startswith("RESULT crit=mem "):
                d = kv(line)
                print(f"{int(d['at_s']):10d} {int(d['MemAvailable'])*1024/1e9:16.3f}"
                      f" {int(d['AnonPages'])*1024/1e9:13.3f} {int(d['Shmem'])*1024/1e6:9.1f}")


main()
