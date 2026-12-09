#!/usr/bin/env python3
"""Gate 2's rule over RESULT lines.

    python3 -I analyze.py <results.txt>... [--label NAME]

For each statistic: per arm, the median over trials of the trial values; the
v5 reference is the median of the three v5 arms' figures; the floor is the
largest pairwise difference among them; T = max(floor, MIN x reference),
MIN 3% (5% for Q1); v6 passes when it is no worse than reference + T (lower
is better) or reference - T (higher is better). The placebo applies the same
rule to the third v5 arm against the other two (their own floor), with the
minimum effect, on the same set.
"""
import re
import statistics
import sys
from collections import defaultdict


def parse(paths):
    rows = []
    for p in paths:
        for line in open(p, errors="replace"):
            i = line.find("RESULT ")
            if i < 0:
                continue
            kv = dict(re.findall(r"(\w+)=(\S+)", line[i + 7 :]))
            rows.append(kv)
    return rows


def fnum(x):
    try:
        v = float(x)
    except (TypeError, ValueError):
        return None
    return None if v != v else v


def rule(fig, v5, cand, higher, minfrac):
    vals = [fig[a] for a in v5]
    ref = statistics.median(vals)
    floor = max(abs(a - b) for a in vals for b in vals)
    t = max(floor, minfrac * abs(ref))
    c = fig[cand]
    ok = c >= ref - t if higher else c <= ref + t
    return ref, floor, t, c, ok


def placebo(fig, v5, higher, minfrac):
    a, b, c = v5
    ref = (fig[a] + fig[b]) / 2
    floor = abs(fig[a] - fig[b])
    t = max(floor, minfrac * abs(ref))
    ok = fig[c] >= ref - t if higher else fig[c] <= ref + t
    return ok


def figures(rows, key):
    per = defaultdict(list)
    for r in rows:
        v = fnum(r.get(key))
        if v is not None:
            per[r["arm"]].append(v)
    return {a: statistics.median(v) for a, v in per.items()}, {a: len(v) for a, v in per.items()}


def report(name, rows, key, higher=False, minfrac=0.03, cands=None):
    fig, n = figures(rows, key)
    v5 = sorted(a for a in fig if a.startswith("v5"))
    if len(v5) != 3:
        print(f"{name} {key}: need three v5 arms, have {v5}")
        return []
    out = []
    pl = placebo(fig, v5, higher, minfrac)
    for cand in cands or sorted(a for a in fig if not a.startswith("v5")):
        if cand not in fig:
            continue
        ref, floor, t, c, ok = rule(fig, v5, cand, higher, minfrac)
        arms = " ".join(f"{a}={fig[a]:.4g}" for a in v5)
        print(
            f"{name:28s} {key:16s} {cand:8s} v6={c:<10.4g} ref={ref:<10.4g} floor={floor:<9.3g} "
            f"T={t:<9.3g} {'PASS' if ok else 'FAIL'}  diff={(c - ref) / ref * 100 if ref else 0:+.1f}%  "
            f"[{arms}] n={n[cand]} placebo={'pass' if pl else 'FAIL'}"
        )
        out.append((name, key, cand, ok, pl))
    return out


def main():
    args = [a for a in sys.argv[1:] if not a.startswith("--")]
    rows = parse(args)
    res = []
    by = defaultdict(list)
    for r in rows:
        by[r.get("crit")].append(r)
    # W1, W2
    w = by.get("W1W2", [])
    for s in sorted({r["set"] for r in w}):
        rs = [r for r in w if r["set"] == s]
        for k in ["tick_med_us", "tick_p99_us", "timer_sum_ms", "seal_med_us", "seal_p90_us"]:
            res += report(f"W set={s}", rs, k)
        for k in ["seal_e2e_med_us", "seal_e2e_p90_us", "punch_ms", "timer_syncs", "timer_n"]:
            fig, _ = figures(rs, k)
            print(f"{'  reported':28s} {k:16s} " + " ".join(f"{a}={v:.4g}" for a, v in sorted(fig.items())))
    # R1, R3, R4
    for crit, keys, higher in [
        ("R1", ["ms"], False),
        ("R3", ["mbps"], True),
        ("R4", ["med_us", "p99_us"], False),
    ]:
        rr = by.get(crit, [])
        for s in sorted({r["set"] for r in rr}):
            for cold in sorted({r["cold"] for r in rr}):
                rs = [r for r in rr if r["set"] == s and r["cold"] == cold]
                for k in keys:
                    res += report(f"{crit} set={s} cold={cold}", rs, k, higher)
                if crit == "R4":
                    for band in ["small", "mid", "big"]:
                        nb = [fnum(r.get(f"{band}_n")) or 0 for r in rs]
                        if nb and min(nb) >= 100:
                            for k in ["med_us", "p99_us"]:
                                res += report(f"R4 set={s} cold={cold} {band}", rs, f"{band}_{k}")
                        else:
                            print(f"R4 set={s} cold={cold} {band}: n={max(nb) if nb else 0} (<100, not gated)")
    # R2
    rr = by.get("R2", [])
    for pt in sorted({r["point"] for r in rr}):
        rs = [r for r in rr if r["point"] == pt]
        res += report(f"R2 point={pt}", rs, "ms")
        fig = defaultdict(list)
        for r in rs:
            fig[r["arm"]].append(float(r["ms"]))
        print("   slowest of n: " + " ".join(f"{a}={max(v):.3f}ms(n={len(v)})" for a, v in sorted(fig.items())))
        for r in rs:
            if r["arm"].startswith("v6"):
                il, sr, sb = int(r["index_len"]), int(r["since_records"]), int(r["since_bytes"])
                lim_b = max(16 << 20, 4 * il)
                if sb > lim_b or sr > 4096 + 1:
                    print(f"   R2 cadence EXCEEDED: {r}")
        v6 = [r for r in rs if r["arm"].startswith("v6")]
        if v6:
            print(
                "   v6 opens: max since_bytes=%d max since_records=%d index_len=%s restarts=%d"
                % (
                    max(int(r["since_bytes"]) for r in v6),
                    max(int(r["since_records"]) for r in v6),
                    sorted({int(r["index_len"]) for r in v6})[-1],
                    sum(int(r["restarts"]) for r in v6),
                )
            )
    # Q1, Q2
    q = by.get("Q1", [])
    for s in sorted({r["set"] for r in q}):
        rs = [r for r in q if r["set"] == s]
        for sec in sorted({r["section"] for r in rs}):
            sub = [r for r in rs if r["section"] == sec]
            res += report(f"Q1 set={s} {sec}", sub, "ms", minfrac=0.05)
    q = by.get("Q2", [])
    for s in sorted({r["set"] for r in q}):
        res += report(f"Q2 set={s}", [r for r in q if r["set"] == s], "ms")
    # R5, reported: medians over trials, per cache state.
    r5 = by.get("R5", [])
    for cold in sorted({r["cold"] for r in r5}):
        rs = [r for r in r5 if r["cold"] == cold]
        med = lambda k: statistics.median(float(r[k]) for r in rs)
        print(
            f"R5 cold={cold} n={len(rs)} open_convert_s={med('open_convert_s'):.3f} "
            f"inplace_s={med('inplace_s'):.3f} open_mbps={med('open_mbps'):.1f} "
            f"inplace_mbps={med('inplace_mbps'):.1f} src_bytes={rs[0]['src_bytes']} "
            f"converted_alloc={rs[0]['converted_alloc']}"
        )
    # Correctness 1 and 2, and S1 on I4.
    for r in by.get("equiv", []):
        print(f"correctness 1: {r['a']} vs {r['b']} lines={r['lines_a']}/{r['lines_b']} equal={r['equal']}")
    for r in by.get("answers", []):
        done = r.get("complete", "unknown (no exit status recorded)")
        print(f"correctness 2: queries={r['queries']} equal={r['equal']} complete={done}")
    s1 = {r["arm"]: r for r in by.get("S1", [])}
    if "v6c" in s1:
        v5 = [int(s1[a]["alloc"]) for a in sorted(s1) if a.startswith("v5")]
        ref = statistics.median(v5)
        c = s1["v6c"]
        alloc, app = int(c["alloc"]), int(c["apparent"])
        print(
            f"S1 (I4) v6c alloc={alloc} apparent={app} v5={v5} ref={ref:.0f} "
            f"alloc {'PASS' if alloc <= ref else 'FAIL'}; apparent-allocated={app - alloc} "
            f"{'PASS' if app - alloc <= 4096 else 'FAIL'} (one block, 4096)"
        )
    fails = [r for r in res if not r[3]]
    pfails = len({(r[0], r[1]) for r in res if not r[4]})
    print(f"\ncomparisons={len(res)} fails={len(fails)} placebo_fails={pfails}")
    for f in fails:
        print("FAIL", f)


if __name__ == "__main__":
    main()
