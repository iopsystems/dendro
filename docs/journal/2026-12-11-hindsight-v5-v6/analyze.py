#!/usr/bin/env python3
"""Summarise run.sh output: analyze.py <run.log>... (one per host).

Per host and arm, over the steady window (15m arms: from 1800 s; 4h arms:
from 15000 s): allocated and apparent bytes (mean, max, mean per v6 rebase
interval), live bytes (v5: segment + live-row bytes; v6: L), bytes appended
per hour (v6 space-stats; all arms /proc write_bytes), Index (kind 3) bytes
appended per hour, dendro-writer on-CPU ms per 60 s, process CPU-s per hour
(utime + stime), VmRSS mean and the last VmHWM. Then, per dump, Q1, Q2 and
R1: cold (one trial) and warm (median of three) wall time and peak RSS. Q1's
time is the sum of its sections' times, leaving out every section that ran
out of memory on any dump on that host. Last, a table per lookback over all
hosts (and per filesystem): each column's mean and range per arm, the ratio
v6fix / v5, the v5a-v5b floor and the v6main / v6fix control. Text only.
"""
import json
import re
import statistics as st
import sys

STEADY = {"15m": 1800, "4h": 15000}
MB = 1e6


def kv(line):
    return dict(re.findall(r"(\w+)=(\S+)", line))


def parse(path):
    host = {}
    space, live, stats, proc = {}, {}, {}, {}
    q = {"time": [], "sec": [], "oom": [], "r1": []}
    for line in open(path, errors="replace"):
        if not line.startswith("RESULT "):
            continue
        d = kv(line)
        c = d.get("crit")
        if c == "host":
            host = d
        elif c == "space":
            space.setdefault(d["arm"], []).append((int(d["at_s"]), int(d["alloc"]), int(d["apparent"])))
        elif c == "live":
            v = int(d["seg_bytes"]) + int(d["live_row_bytes"]) if d["arm"].startswith("v5") else int(d["L"])
            live.setdefault(d["arm"], []).append((int(d["at_s"]), v))
        elif c == "stats":
            j = json.loads(line.split("line=", 1)[1])
            stats.setdefault(d["arm"], []).append((int(d["at_s"]), j))
        elif c == "proc":
            proc.setdefault(d["arm"], []).append(
                (int(d["wall_ms"]), int(d["writer_run_ns"]), int(d["proc_run_ns"]), int(d.get("write_bytes", 0)),
                 int(d.get("utime", 0) or 0) + int(d.get("stime", 0) or 0), int(d.get("rss_kb", 0) or 0),
                 int(d.get("hwm_kb", 0) or 0))
            )
        elif c == "time":
            q["time"].append(d)
        elif c == "Q1" and d.get("section") != "TOTAL":
            q["sec"].append(d)
        elif c == "oom":
            q["oom"].append(d)
        elif c == "R1":
            q["r1"].append(d)
    host["q"] = q
    return host, space, live, stats, proc


def per_hour(pts):
    """(seconds, cumulative) -> rate per hour between first and last."""
    if len(pts) < 2 or pts[-1][0] == pts[0][0]:
        return None
    return (pts[-1][1] - pts[0][1]) * 3600 / (pts[-1][0] - pts[0][0])


def summarise(path):
    host, space, live, stats, proc = parse(path)
    out = {}
    for arm, s in sorted(space.items()):
        lb = arm.split("-")[1]
        t0 = STEADY[lb]
        ss = [x for x in s if x[0] >= t0]
        if not ss:
            continue
        r = {
            "n": len(ss),
            "alloc_mean": st.mean(x[1] for x in ss),
            "alloc_max": max(x[1] for x in ss),
            "app_mean": st.mean(x[2] for x in ss),
            "app_max": max(x[2] for x in ss),
        }
        lv = [v for t, v in live.get(arm, []) if t >= t0]
        r["live_mean"] = st.mean(lv) if lv else None
        sl = [(t, j) for t, j in stats.get(arm, []) if t >= t0]
        if sl:
            reb = {t: j.get("rebases", 0) for t, j in sl}
            r["rebases"] = (sl[0][1].get("rebases", 0), sl[-1][1].get("rebases", 0))
            by = {}
            for t, a, p in ss:
                if t in reb:
                    by.setdefault(reb[t], []).append((a, p))
            r["per_rebase"] = {k: (st.mean(a for a, _ in v), st.mean(p for _, p in v), len(v)) for k, v in sorted(by.items())}
            tot = [(t, sum(b for _, b in j.get("appended", {}).values())) for t, j in sl]
            idx = [(t, j.get("appended", {}).get("3", [0, 0])[1]) for t, j in sl]
            r["app_per_h"] = per_hour(tot)
            r["index_per_h"] = per_hour(idx)
            r["index_n_per_h"] = per_hour([(t, j.get("appended", {}).get("3", [0, 0])[0]) for t, j in sl])
        pr = proc.get(arm, [])
        t_start = pr[0][0] if pr else 0
        pr = [x for x in pr if (x[0] - t_start) / 1000 >= t0]
        if len(pr) >= 2:
            w = [
                (b[1] - a[1]) / 1e6 * 60000 / (b[0] - a[0])
                for a, b in zip(pr, pr[1:])
                if b[0] > a[0]
            ]
            w.sort()
            r["writer_ms60_median"] = st.median(w)
            r["writer_ms60_p90"] = w[int(0.9 * (len(w) - 1))]
            r["writer_ms60_max"] = w[-1]
            r["writer_ms60_mean"] = st.mean(w)
            r["proc_ms60_mean"] = (pr[-1][2] - pr[0][2]) / 1e6 * 60000 / (pr[-1][0] - pr[0][0])
            r["wbytes_per_h"] = per_hour([(x[0] / 1000, x[3]) for x in pr])
            tck = int(host.get("clk_tck", 100))
            r["cpu_s_per_h"] = per_hour([(x[0] / 1000, x[4] / tck) for x in pr])
            r["rss_mean_kb"] = st.mean(x[5] for x in pr)
            r["hwm_kb"] = pr[-1][6]
        out[arm] = r
    return host, out


def queries(host):
    """{arm: {(q, mode): (wall_ms, maxrss_kb, ok)}}, warm as the median."""
    q = host["q"]
    bad = {d["section"] for d in q["oom"]}
    rows = {}
    for d in q["time"]:
        arm, trial = d["arm"], d["trial"]
        key = (d["q"], d["mode"])
        ok = d["rc"] == "0"
        if d["q"] == "Q1":
            ms = sum(float(x["ms"]) for x in q["sec"]
                     if x["arm"] == arm and x["trial"] == trial and x["section"] not in bad)
            if not ok:
                continue  # its retry, with the section skipped, is the one counted
        elif d["q"] == "R1":
            ms = next((float(x["ms"]) for x in q["r1"] if x["arm"] == arm and x["trial"] == "0"
                       and x["cold"] == ("linux" if d["mode"] == "cold" else "none")), None)
            ms = float(d["wall_ms"]) if ms is None else ms
        else:
            ms = float(d["wall_ms"])
        rows.setdefault(arm, {}).setdefault(key, []).append((ms, int(d["maxrss_kb"]), ok, float(d["wall_ms"])))
    out = {}
    for arm, ks in rows.items():
        for key, v in ks.items():
            out.setdefault(arm, {})[key] = (
                st.median(x[0] for x in v), max(x[1] for x in v), all(x[2] for x in v), st.median(x[3] for x in v), len(v))
    return out, bad


def f(x, d=1, scale=MB):
    return "-" if x is None else f"{x / scale:.{d}f}"


# (label, getter over (summary row, query rows), scale divisor, decimals) for the cross-host table.
def _q(key, i):
    return lambda r, q: (q.get(key) or (None, None))[i]


COLS = [
    ("alloc_mean_MB", lambda r, q: r["alloc_mean"], MB, 1),
    ("alloc_max_MB", lambda r, q: r["alloc_max"], MB, 1),
    ("apparent_mean_MB", lambda r, q: r["app_mean"], MB, 1),
    ("appended_MB/h", lambda r, q: r.get("app_per_h"), MB, 1),
    ("write_bytes_MB/h", lambda r, q: r.get("wbytes_per_h"), MB, 1),
    ("index_MB/h", lambda r, q: r.get("index_per_h"), MB, 1),
    ("live_mean_MB", lambda r, q: r.get("live_mean"), MB, 2),
    ("CPU_s/h", lambda r, q: r.get("cpu_s_per_h"), 1, 1),
    ("writer_ms/60s", lambda r, q: r.get("writer_ms60_mean"), 1, 0),
    ("RSS_mean_MB", lambda r, q: r.get("rss_mean_kb"), 1024, 1),
    ("HWM_MB", lambda r, q: r.get("hwm_kb"), 1024, 1),
    ("Q1_cold_ms", _q(("Q1", "cold"), 0), 1, 0),
    ("Q1_cold_RSS_MB", _q(("Q1", "cold"), 1), 1024, 0),
    ("Q1_warm_ms", _q(("Q1", "warm"), 0), 1, 0),
    ("Q1_warm_RSS_MB", _q(("Q1", "warm"), 1), 1024, 0),
    ("Q2_cold_ms", _q(("Q2", "cold"), 0), 1, 0),
    ("Q2_cold_RSS_MB", _q(("Q2", "cold"), 1), 1024, 1),
    ("Q2_warm_ms", _q(("Q2", "warm"), 0), 1, 1),
    ("Q2_warm_RSS_MB", _q(("Q2", "warm"), 1), 1024, 1),
    ("R1_cold_ms", _q(("R1", "cold"), 0), 1, 0),
    ("R1_warm_ms", _q(("R1", "warm"), 0), 1, 1),
]


def cross(hosts):
    """Per lookback: each column's mean over hosts and its range per arm; the
    ratio v6fix / v5 (v5 = mean of v5a and v5b on the same host), the A-vs-A
    floor |v5a - v5b| / v5, and the control v6main / v6fix, each as mean and
    [min, max] over hosts."""
    def val(h, arm, col):
        out, qs = h
        r = out.get(arm)
        if r is None:
            return None
        x = col[1](r, qs.get(arm, {}))
        return None if x is None else x / col[2]

    def agg(xs):
        xs = [x for x in xs if x is not None]
        return (st.mean(xs), min(xs), max(xs)) if xs else None

    print("== across hosts (mean [min, max] over the hosts given)")
    for lb in ("15m", "4h"):
        arms = [f"{a}-{lb}" for a in ("v5a", "v5b", "v6main", "v6fix")]
        print(f"-- lookback {lb}")
        print(f"{'column':18} " + " ".join(f"{a:>22}" for a in arms)
              + f" {'v6fix/v5':>20} {'|v5a-v5b|/v5':>20} {'v6main/v6fix':>20}")
        for col in COLS:
            cells = []
            for arm in arms:
                a = agg(val(h, arm, col) for h in hosts)
                cells.append("-" if a is None else f"{a[0]:.{col[3]}f} [{a[1]:.{col[3]}f}, {a[2]:.{col[3]}f}]")
            rat, flo, ctl = [], [], []
            for h in hosts:
                a, b = val(h, f"v5a-{lb}", col), val(h, f"v5b-{lb}", col)
                m, x = val(h, f"v6main-{lb}", col), val(h, f"v6fix-{lb}", col)
                if a is not None and b is not None and (a + b) > 0:
                    v5 = (a + b) / 2
                    flo.append(abs(a - b) / v5)
                    if x is not None:
                        rat.append(x / v5)
                if m is not None and x:
                    ctl.append(m / x)
            ratio = [("-" if not z else f"{agg(z)[0]:.2f} [{agg(z)[1]:.2f}, {agg(z)[2]:.2f}]") for z in (rat, flo, ctl)]
            print(f"{col[0]:18} " + " ".join(f"{c:>22}" for c in cells) + " " + " ".join(f"{c:>20}" for c in ratio))


def main():
    allr = {}
    hosts = []
    for p in sys.argv[1:]:
        host, out = summarise(p)
        name = f"{host.get('fs', '?')} set {host.get('set', '?')} ({host.get('host', '?')})"
        allr[name] = out
        hosts.append((out, queries(host)[0]))
        print(f"== {name}")
        print("arm          n  alloc_mean alloc_max app_mean app_max live_mean  app/h  idx/h idx_n/h wbytes/h  wr_ms60 med/p90/max/mean  proc_ms60")
        for arm, r in out.items():
            print(
                f"{arm:12} {r['n']:2} {f(r['alloc_mean']):>10} {f(r['alloc_max']):>9} {f(r['app_mean']):>8} {f(r['app_max']):>7}"
                f" {f(r['live_mean']):>9} {f(r.get('app_per_h')):>6} {f(r.get('index_per_h')):>6} {f(r.get('index_n_per_h'), 0, 1):>7}"
                f" {f(r.get('wbytes_per_h')):>8}  {f(r.get('writer_ms60_median'), 0, 1)}/{f(r.get('writer_ms60_p90'), 0, 1)}/{f(r.get('writer_ms60_max'), 0, 1)}/{f(r.get('writer_ms60_mean'), 0, 1)}"
                f"  {f(r.get('proc_ms60_mean'), 0, 1)}"
            )
            if r.get("per_rebase"):
                print("    per rebase interval (rebases: alloc_mean MB, apparent_mean MB, samples): "
                      + "; ".join(f"{k}: {a / MB:.1f}, {p / MB:.1f}, {n}" for k, (a, p, n) in r["per_rebase"].items()))
        print("arm          CPU-s/h  RSS_mean_MB  HWM_MB")
        for arm, r in out.items():
            print(f"{arm:12} {f(r.get('cpu_s_per_h'), 1, 1):>8} {f(r.get('rss_mean_kb'), 1, 1024):>12} {f(r.get('hwm_kb'), 1, 1024):>7}")
        qs, bad = queries(host)
        print(f"queries (ms, peak RSS MB; warm = median of n; Q1 sections excluded: {','.join(sorted(bad)) or 'none'})")
        for arm in sorted(qs):
            cells = []
            for qq in ("Q1", "Q2", "R1"):
                for m in ("cold", "warm"):
                    v = qs[arm].get((qq, m))
                    cells.append(f"{qq}{m[0]} " + ("-" if not v else f"{v[0]:.0f}/{v[1] / 1024:.0f}{'' if v[2] else '!'}(n{v[4]})"))
            print(f"  {arm:12} " + "  ".join(cells))
        for lb in ("15m", "4h"):
            a, b = out.get(f"v5a-{lb}"), out.get(f"v5b-{lb}")
            if a and b:
                print(f"  floor {lb}: |v5a-v5b| alloc_mean {abs(a['alloc_mean'] - b['alloc_mean']) / MB:.1f} MB, "
                      f"live_mean {abs((a['live_mean'] or 0) - (b['live_mean'] or 0)) / MB:.1f} MB")
                v5 = (a["alloc_mean"] + b["alloc_mean"]) / 2
                for v in ("v6main", "v6fix"):
                    r = out.get(f"{v}-{lb}")
                    if r:
                        print(f"  {v}-{lb} / v5 mean alloc: {r['alloc_mean'] / v5:.2f}x; max: {r['alloc_max'] / max(a['alloc_max'], b['alloc_max']):.2f}x")
    print("== across hosts: alloc_mean MB per host")
    arms = sorted({a for o in allr.values() for a in o})
    for arm in arms:
        vals = [o[arm]["alloc_mean"] / MB for o in allr.values() if arm in o]
        print(f"{arm:12} " + " ".join(f"{v:.1f}" for v in vals) + f"   mean {st.mean(vals):.1f}")
    cross(hosts)
    fs = {}
    for (name, _), h in zip(allr.items(), hosts):
        fs.setdefault(name.split()[0], []).append(h)
    if len(fs) > 1:
        for k, hs in sorted(fs.items()):
            print(f"== {k} only")
            cross(hs)


if __name__ == "__main__":
    main()
