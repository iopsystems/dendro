#!/usr/bin/env python3
"""Gate 2's W3, S1 (on I2), S2 and S3 over one I2 or I3 run's RESULT lines.

    python3 -I analyze_live.py <run.log> [--i3]

Reads the lines `linux-run.sh` writes: `crit=space` and `crit=live` per
sample, `crit=stats` (the `v6a` space-stats line the sample was taken at),
`crit=W3sig` and `crit=W3close`, and `crit=S1live`. Text only.
"""
import json
import re
import statistics
import sys
from collections import defaultdict

MIB = 1 << 20
BLOCK = 4096


def parse(path):
    rows = []
    for line in open(path, errors="replace"):
        i = line.find("RESULT ")
        if i < 0:
            continue
        rest = line[i + 7 :].strip()
        kv = {}
        m = re.search(r"\bline=(\{.*\})\s*$", rest)
        if m:
            kv["line"] = json.loads(m.group(1))
            rest = rest[: m.start()]
        kv.update(dict(re.findall(r"(\w+)=(\S+)", rest)))
        rows.append(kv)
    return rows


def slope(pts):
    """Least-squares slope of y against x."""
    n = len(pts)
    if n < 2:
        return float("nan")
    mx = sum(x for x, _ in pts) / n
    my = sum(y for _, y in pts) / n
    sxx = sum((x - mx) ** 2 for x, _ in pts)
    return sum((x - mx) * (y - my) for x, y in pts) / sxx if sxx else float("nan")


def main():
    args = [a for a in sys.argv[1:] if not a.startswith("--")]
    i3 = "--i3" in sys.argv
    rows = parse(args[0])
    by = defaultdict(list)
    for r in rows:
        by[r.get("crit")].append(r)
    v5 = ["v5a", "v5b", "v5c"]

    # Samples: allocated bytes per arm, and v6a's live line and stats line.
    space = defaultdict(dict)
    live = {}
    stats = {}
    wall = {}
    for r in by["space"]:
        if "sample" in r:
            space[int(r["sample"])][r["arm"]] = int(r["alloc"])
            wall[int(r["sample"])] = int(r["wall_ms"])
    for r in by["live"]:
        if "sample" in r and r["arm"] == "v6a":
            live[int(r["sample"])] = r
    for r in by["stats"]:
        stats[int(r["sample"])] = r["line"]
    samples = sorted(s for s in space if all(a in space[s] for a in v5 + ["v6a"]))
    if not samples:
        print("no complete samples")
    t0 = None
    for r in rows:
        if r.get("crit") == "host":
            print("host", r.get("host"), "fs", r.get("fs"), "set", r.get("set"))
    # Elapsed time of each sample from the first one; the first sample is
    # written 10 minutes after the start (the space-stats period).
    if samples:
        t0 = wall[samples[0]] - 600_000
    fails = []
    print(
        "%-6s %-7s %14s %14s %10s %14s %8s %8s %10s %10s %12s"
        % ("sample", "t_min", "v6a_alloc", "v5_ref", "floor", "B", "within", "refused", "punchable", "lim", "age_s")
    )
    first_gate = 30 if not i3 else 60
    pts6, pts5 = [], defaultdict(list)
    for s in samples:
        a = space[s]
        tmin = (wall[s] - t0) / 60000
        vals = [a[k] for k in v5]
        ref = statistics.median(vals)
        floor = max(vals) - min(vals)
        st = stats.get(s, {})
        terms = {
            "wal": st.get("wal_record_bytes", 0),
            "await": st.get("awaiting_index_bytes", 0),
            "dead": st.get("dead_bytes", 0),
        }
        b = 17 * MIB + sum(terms.values())
        ok1 = a["v6a"] <= ref + floor + b
        refused = st.get("punches_refused", 0)
        lim = 4 * MIB + st.get("last_commit_punchable_increase", 0)
        ok2 = refused == 0 and st.get("punchable_bytes", 0) <= lim
        lv = live.get(s)
        ok3 = None
        if lv is not None and "live_records" in lv:
            bound = int(lv["L"]) + 17 * MIB + lim + 2 * BLOCK * int(lv["live_records"])
            ok3 = a["v6a"] <= bound
        age = None
        ok4 = None
        if st.get("oldest_wal_record_ts") is not None and st.get("newest_ts") is not None:
            age = (st["newest_ts"] - st["oldest_wal_record_ts"]) / 1e9
            ok4 = age <= 360
        gated = tmin >= first_gate - 1
        if gated:
            # S3 gates only the first; the others are S2's, reported for I3.
            checks = [("alloc<=ref+floor+B", ok1)]
            if not i3:
                checks += [("punch", ok2), ("L-bound", ok3), ("age", ok4)]
            for name, ok in checks:
                if ok is False:
                    fails.append((s, round(tmin), name))
        print(
            "%-6d %-7.1f %14d %14d %10d %14d %8s %8d %10d %10d %12s  wal=%d await=%d dead=%d punched=%d rebases=%s L=%s%s"
            % (
                s,
                tmin,
                a["v6a"],
                ref,
                floor,
                b,
                ok1,
                refused,
                st.get("punchable_bytes", 0),
                lim,
                "%.0f" % age if age is not None else "-",
                terms["wal"],
                terms["await"],
                terms["dead"],
                st.get("punched_bytes", 0),
                st.get("rebases", "-"),
                lv["L"] if lv else "-",
                "" if gated else " (before the gated window)",
            )
        )
        pts6.append((tmin, a["v6a"]))
        for k in v5:
            pts5[k].append((tmin, a[k]))
    if samples:
        end = pts6[-1][0]
        if not i3:
            # S2: growth rate over the last 2 hours.
            win = lambda p: [(x, y) for x, y in p if x >= end - 120 - 0.5]
            s6 = slope(win(pts6))
            s5 = [slope(win(pts5[k])) for k in v5]
            ref = statistics.median(s5)
            floor = max(s5) - min(s5)
            ok = s6 <= ref + floor + 0.05 * abs(ref)
            print(
                "S2 rate (bytes/min, last 2 h): v6a=%.0f v5=%s ref=%.0f floor=%.0f allowance=%.0f %s"
                % (s6, ["%.0f" % x for x in s5], ref, floor, floor + 0.05 * abs(ref), "PASS" if ok else "FAIL")
            )
            if not ok:
                fails.append(("rate", s6, ref))
        else:
            # S3: growth from 2 h to 4 h as a fraction of the 2 h value.
            def at(p, m):
                return min(p, key=lambda q: abs(q[0] - m))[1]

            g = lambda p: (at(p, end) - at(p, 120)) / at(p, 120)
            g6 = g(pts6)
            g5 = [g(pts5[k]) for k in v5]
            ref = statistics.median(g5)
            ok = g6 <= ref + 0.02
            print(
                "S3 growth 2h->4h: v6a=%+.2f%% v5=%s ref=%+.2f%% %s"
                % (g6 * 100, ["%+.2f%%" % (x * 100) for x in g5], ref * 100, "PASS" if ok else "FAIL")
            )
            if not ok:
                fails.append(("growth", g6, ref))

    # W3: close time from SIGTERM.
    sig = {r["arm"]: int(r["sigterm_ms"]) for r in by["W3sig"]}
    close = {r["arm"]: r["line"] for r in by["W3close"] if isinstance(r.get("line"), dict)}
    if sig:
        t = {a: (close[a]["wall_ms"] - sig[a]) / 1000 for a in sig if a in close}
        print("W3 close s: " + " ".join("%s=%.3f" % (a, t[a]) for a in sorted(t)))
        if "v6a" in t and all(a in t for a in v5):
            slow = max(t[a] for a in v5)
            ok = t["v6a"] <= slow + 5 and t["v6a"] <= 10
            c = close["v6a"]
            rate = c.get("rebase_copied_bytes", 0) / c["rebase_ms"] * 1000 / 1e6 if c.get("rebase_ms") else None
            print(
                "W3 v6a=%.3f s slowest v5=%.3f s %s; rebase=%s reason=%s live=%s copied=%s ms=%s rate=%s MB/s"
                % (
                    t["v6a"],
                    slow,
                    "PASS" if ok else "FAIL",
                    c.get("rebase"),
                    c.get("rebase_reason", c.get("reason")),
                    c.get("rebase_live_bytes"),
                    c.get("rebase_copied_bytes"),
                    c.get("rebase_ms"),
                    "%.1f" % rate if rate else "-",
                )
            )
            if rate:
                # Live bytes the rebase copies inside its 5 s deadline.
                print("W3 largest live size inside 5 s at that rate: %.0f MB" % (rate * 5))
            if not ok:
                fails.append(("W3", t["v6a"], slow))
    # S1 on I2: the finished files.
    s1 = {r["arm"]: r for r in by["S1live"]}
    if s1 and all(a in s1 for a in v5 + ["v6a"]):
        vals = [int(s1[a]["alloc"]) for a in v5]
        ref = statistics.median(vals)
        floor = max(vals) - min(vals)
        v6 = int(s1["v6a"]["alloc"])
        ok = v6 <= ref + floor
        print(
            "S1 (I2) v6a alloc=%d apparent=%s v5=%s ref=%d floor=%d %s"
            % (v6, s1["v6a"]["apparent"], vals, ref, floor, "PASS" if ok else "FAIL")
        )
        if not ok:
            fails.append(("S1 I2", v6, ref))
    for r in by["early_exit"]:
        print("EARLY EXIT", r)
    print("fails:", fails if fails else "none")


if __name__ == "__main__":
    main()
