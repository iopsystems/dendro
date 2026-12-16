#!/usr/bin/env python3
"""Summarise run.sh output: analyze.py [--from=S] [--until=S] <run.log>...
(one per host; each run.log's directory also holds that host's
space-stats-<arm> files). --until=S applies to the run.log after it: samples
taken after S seconds from the start, and rebases after it, are left out
(for a run whose recording stopped at S, or to look at the part of a run
before some event), and that host's queries are printed but left out of the
tables across hosts, since its dumps hold what the buffers held at S.
--from=S applies to the run.log after it: the steady window starts at S (or
at the lookback's own start, if later), for the size, write-cost and cycle
figures alike; its queries are kept. The two together cut a run into
regimes, for example before and after a change on the host partway through.
Two limits: the HWM column is the process's VmHWM at its last sample kept,
a lifetime peak, so --from does not scope it (after --from it is the whole
run's peak; with --until, the peak up to S). And the proc figures (CPU,
writer ms, write_bytes, RSS) are windowed from the first proc sample's
time, while --until and the other figures count from the host's t0; the
two differ by under a second in the 2026-12-15 runs.

Per host and arm, over the steady window (15m arms: from 1800 s; 4h arms:
from 15000 s): allocated and apparent bytes (mean, max; v5's main file,
-wal and -shm apart), the bytes eofmap finds beyond each file's size, live
bytes (v5: segment + live-row bytes; v6: L), bytes appended per hour (v6
space-stats; all arms /proc write_bytes), Index (kind 3) bytes appended per
hour, dendro-writer on-CPU ms per 60 s, process CPU-s per hour (utime +
stime), VmRSS mean and the last VmHWM.

Each v6 arm's rebases, from its space-stats file: when each ran or was
skipped (seconds from the start), its trigger, time and bytes, the reason
for a skip, and the end counters `rebases` and `rebases_skipped`. Allocated
at every sample, per arm, so the cycle shows. Over whole rebase cycles in
the steady window (from the first rebase at or after the window's start to
the last rebase), each v6 arm's mean and max allocated against v5's over
the same samples, and the floor |v5a - v5b| / v5 over those samples.

Then, per dump, Q1, Q2 and R1: cold (one trial) and warm (median of the
three warm trials) wall time and peak RSS. Q1 is given two ways: the sum of
its sections' times, leaving out every section that ran out of memory on
any dump on that host, and the process's wall time. R1's time is the one
its own process printed, paired with that process's time line.

Last, a table per lookback over all hosts (and per filesystem): each
column's mean and range per arm, each v6 arm over v5 (v5 = mean of v5a and
v5b on the same host), the v5a-v5b floor, and the v6 arms against each
other. Text only.
"""
import json
import os
import re
import statistics as st
import sys

STEADY = {"15m": 1800, "4h": 15000}
MB = 1e6
V6 = ("v6main", "v6fix", "v6carry", "v6cc")


def kv(line):
    return dict(re.findall(r"(\w+)=(\S+)", line))


def parse(path, until=None):
    host = {"fs": {}}
    space, live, stats, proc, eof = {}, {}, {}, {}, {}
    q = {"time": [], "sec": [], "oom": [], "r1": []}
    last_r1 = None
    for line in open(path, errors="replace"):
        if " hindsight started at " in line and "t0_ms" not in host:
            host["t0_ms"] = int(line.split()[-1]) * 1000
        if not line.startswith("RESULT "):
            continue
        d = kv(line)
        c = d.get("crit")
        if until is not None and "at_s" in d and int(d["at_s"]) > until:
            continue
        if (until is not None and c == "proc" and "t0_ms" in host
                and (int(d["wall_ms"]) - host["t0_ms"]) / 1000 > until):
            continue
        if c == "host":
            host.update(d)
            if "plan" not in d:  # the first run: one filesystem per host
                host["fs"] = {"15m": d.get("fs", "?"), "4h": d.get("fs", "?")}
        elif c == "fs":
            host["fs"][d["lb"]] = d["fs"]
        elif c == "t0":
            host["t0_ms"] = int(d["wall_ms"])
        elif c == "space":
            space.setdefault(d["arm"], []).append(
                (int(d["at_s"]), int(d["alloc"]), int(d["apparent"]),
                 {k: int(d.get(f"alloc_{k}", 0)) for k in ("main", "wal", "shm")}))
        elif c == "eofmap":
            e = eof.setdefault(d["arm"], {}).setdefault(int(d["at_s"]), [0, 0, 0])
            e[0] += int(d["beyond_eof"])
            e[1] += int(d["in_eof"])
            e[2] += int(d["blocks_bytes"])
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
            if d["q"] == "R1":
                d["r1_ms"] = None if last_r1 is None else float(last_r1["ms"])
                last_r1 = None
            q["time"].append(d)
        elif c == "Q1" and d.get("section") != "TOTAL":
            q["sec"].append(d)
        elif c == "oom":
            q["oom"].append(d)
        elif c == "R1":
            last_r1 = d
    host["q"] = q
    host["until"] = until
    host["rebases"] = rebase_events(path, host.get("t0_ms"), until)
    return host, space, live, stats, proc, eof


def rebase_events(path, t0_ms, until=None):
    """{arm: (events, last line)} from space-stats-<arm> beside run.log. An
    event is (at_s, ran|skipped, trigger, ms, live_bytes, copied_bytes,
    reason, close)."""
    out = {}
    d = os.path.dirname(os.path.abspath(path))
    for name in sorted(os.listdir(d)):
        if not name.startswith("space-stats-"):
            continue
        arm = name[len("space-stats-"):]
        ev, last = [], None
        for line in open(os.path.join(d, name), errors="replace"):
            try:
                j = json.loads(line)
            except ValueError:
                continue
            last = j
            if "rebase" in j:
                at = None if t0_ms is None else (j["wall_ms"] - t0_ms) / 1000
                if until is not None and at is not None and at > until:
                    continue
                ev.append((at, j["rebase"], j.get("rebase_trigger", "close" if j.get("close") else "?"),
                           j.get("rebase_ms"), j.get("rebase_live_bytes"), j.get("rebase_copied_bytes"),
                           j.get("rebase_reason"), bool(j.get("close"))))
        out[arm] = (ev, last)
    return out


def per_hour(pts):
    """(seconds, cumulative) -> rate per hour between first and last."""
    if len(pts) < 2 or pts[-1][0] == pts[0][0]:
        return None
    return (pts[-1][1] - pts[0][1]) * 3600 / (pts[-1][0] - pts[0][0])


def lb_of(arm):
    return arm.rsplit("-", 1)[1]


def v_of(arm):
    return arm.rsplit("-", 1)[0]


def steady(host, lb):
    return max(STEADY[lb], host.get("from") or 0)


def summarise(path, until=None, frm=None):
    host, space, live, stats, proc, eof = parse(path, until)
    host["from"] = frm
    out = {}
    for arm, s in sorted(space.items()):
        t0 = steady(host, lb_of(arm))
        ss = [x for x in s if x[0] >= t0]
        if not ss:
            continue
        r = {
            "n": len(ss),
            "series": [(x[0], x[1]) for x in s],
            "wal_series": [(x[0], x[3]["wal"]) for x in s],
            "alloc_mean": st.mean(x[1] for x in ss),
            "alloc_max": max(x[1] for x in ss),
            "app_mean": st.mean(x[2] for x in ss),
            "app_max": max(x[2] for x in ss),
            "parts_mean": {k: st.mean(x[3][k] for x in ss) for k in ("main", "wal", "shm")},
        }
        e = eof.get(arm, {})
        es = [e[t][0] for t, *_ in ss if t in e]
        r["beyond_eof_mean"] = st.mean(es) if es else None
        r["beyond_eof_max"] = max(es) if es else None
        r["beyond_eof"] = {t: v[0] for t, v in e.items()}
        r["eof_check"] = max((abs(v[2] - v[0] - v[1]) for v in e.values()), default=None)
        lv = [v for t, v in live.get(arm, []) if t >= t0]
        r["live_mean"] = st.mean(lv) if lv else None
        sl = [(t, j) for t, j in stats.get(arm, []) if t >= t0]
        if sl:
            tot = [(t, sum(b for _, b in j.get("appended", {}).values())) for t, j in sl]
            idx = [(t, j.get("appended", {}).get("3", [0, 0])[1]) for t, j in sl]
            r["app_per_h"] = per_hour(tot)
            r["index_per_h"] = per_hour(idx)
        pr = proc.get(arm, [])
        t_start = pr[0][0] if pr else 0  # first proc sample, not t0
        pr = [x for x in pr if (x[0] - t_start) / 1000 >= t0]
        if len(pr) >= 2:
            w = [(b[1] - a[1]) / 1e6 * 60000 / (b[0] - a[0]) for a, b in zip(pr, pr[1:]) if b[0] > a[0]]
            r["writer_ms60_mean"] = st.mean(w)
            r["writer_ms60_max"] = max(w)
            r["wbytes_per_h"] = per_hour([(x[0] / 1000, x[3]) for x in pr])
            tck = int(host.get("clk_tck", 100))
            r["cpu_s_per_h"] = per_hour([(x[0] / 1000, x[4] / tck) for x in pr])
            r["rss_mean_kb"] = st.mean(x[5] for x in pr)
            r["hwm_kb"] = pr[-1][6]  # lifetime peak: not scoped by --from
        out[arm] = r
    cycles(host, out)
    return host, out


def cycles(host, out):
    """Per v6 arm: the ran rebases' times; the whole cycles in the steady
    window; mean and max allocated over them, and v5's (mean of v5a and v5b)
    over the same samples. Without two rebases in the window, `cyc` is None."""
    for arm, r in out.items():
        if not v_of(arm).startswith("v6"):
            continue
        ev, last = host["rebases"].get(arm, ([], None))
        ran = [e[0] for e in ev if e[1] == "ran" and not e[7] and e[0] is not None]
        r["ran_at"] = ran
        r["rebase_events"] = ev
        r["rebases_end"] = None if last is None else (last.get("rebases"), last.get("rebases_skipped"))
        lb = lb_of(arm)
        inwin = [t for t in ran if t >= steady(host, lb)]
        r["cyc"] = None
        if len(inwin) < 2:
            continue
        lo, hi = inwin[0], inwin[-1]
        mine = [(t, a) for t, a in r["series"] if lo <= t < hi]
        a5 = dict(out.get(f"v5a-{lb}", {}).get("series", []))
        b5 = dict(out.get(f"v5b-{lb}", {}).get("series", []))
        v5 = [(a5[t] + b5[t]) / 2 for t, _ in mine if t in a5 and t in b5]
        if not mine or not v5:
            continue
        pa = [a5[t] for t, _ in mine if t in a5 and t in b5]
        pb = [b5[t] for t, _ in mine if t in a5 and t in b5]
        r["cyc"] = {
            "lo": lo, "hi": hi, "n": len(mine), "cycles": len(inwin) - 1,
            "mean": st.mean(a for _, a in mine), "max": max(a for _, a in mine),
            "v5_mean": st.mean(v5), "v5_max": max(v5),
            # The A-vs-A floor over the same samples.
            "floor_mean": abs(st.mean(pa) - st.mean(pb)) / st.mean(v5),
            "floor_max": abs(max(pa) - max(pb)) / max(v5),
        }


def queries(host):
    """{arm: {(q, mode): (ms, maxrss_kb, ok, process wall ms, n)}}; warm is the
    median over the warm trials. Q1's ms is the section sum."""
    q = host["q"]
    bad = {d["section"] for d in q["oom"]}
    rows = {}
    for d in q["time"]:
        arm, trial = d["arm"], d["trial"]
        key = (d["q"], d["mode"])
        ok = d["rc"] == "0"
        if d["q"] == "Q1":
            if not ok:
                continue  # its retry, with the section skipped, is the one counted
            ms = sum(float(x["ms"]) for x in q["sec"]
                     if x["arm"] == arm and x["trial"] == trial and x["section"] not in bad)
        elif d["q"] == "R1":
            ms = d["r1_ms"] if d.get("r1_ms") is not None else float(d["wall_ms"])
        else:
            ms = float(d["wall_ms"])
        rows.setdefault(arm, {}).setdefault(key, []).append((ms, int(d["maxrss_kb"]), ok, float(d["wall_ms"]), trial))
    out = {}
    for arm, ks in rows.items():
        for key, v in ks.items():
            out.setdefault(arm, {})[key] = (
                st.median(x[0] for x in v), max(x[1] for x in v), all(x[2] for x in v),
                st.median(x[3] for x in v), len({x[4] for x in v}))
    return out, bad


def f(x, d=1, scale=MB):
    return "-" if x is None else f"{x / scale:.{d}f}"


def _q(key, i):
    return lambda r, q: (q.get(key) or (None,) * 5)[i]


def _cyc(k):
    return lambda r, q: (r.get("cyc") or {}).get(k)


COLS = [
    ("alloc_mean_MB", lambda r, q: r["alloc_mean"], MB, 1),
    ("alloc_max_MB", lambda r, q: r["alloc_max"], MB, 1),
    ("alloc-beyondEOF_MB", lambda r, q: None if r.get("beyond_eof_mean") is None else r["alloc_mean"] - r["beyond_eof_mean"], MB, 1),
    ("beyond_eof_mean_MB", lambda r, q: r.get("beyond_eof_mean"), MB, 1),
    ("cycle_alloc_mean_MB", _cyc("mean"), MB, 1),
    ("cycle_alloc_max_MB", _cyc("max"), MB, 1),
    ("apparent_mean_MB", lambda r, q: r["app_mean"], MB, 1),
    ("appended_MB/h", lambda r, q: r.get("app_per_h"), MB, 1),
    ("write_bytes_MB/h", lambda r, q: r.get("wbytes_per_h"), MB, 1),
    ("index_MB/h", lambda r, q: r.get("index_per_h"), MB, 1),
    ("live_mean_MB", lambda r, q: r.get("live_mean"), MB, 2),
    ("CPU_s/h", lambda r, q: r.get("cpu_s_per_h"), 1, 1),
    ("writer_ms/60s", lambda r, q: r.get("writer_ms60_mean"), 1, 0),
    ("RSS_mean_MB", lambda r, q: r.get("rss_mean_kb"), 1024, 1),
    ("HWM_MB", lambda r, q: r.get("hwm_kb"), 1024, 1),
    ("Q1_cold_sum_ms", _q(("Q1", "cold"), 0), 1, 0),
    ("Q1_cold_proc_ms", _q(("Q1", "cold"), 3), 1, 0),
    ("Q1_cold_RSS_MB", _q(("Q1", "cold"), 1), 1024, 0),
    ("Q1_warm_sum_ms", _q(("Q1", "warm"), 0), 1, 0),
    ("Q1_warm_proc_ms", _q(("Q1", "warm"), 3), 1, 0),
    ("Q1_warm_RSS_MB", _q(("Q1", "warm"), 1), 1024, 0),
    ("Q2_cold_ms", _q(("Q2", "cold"), 0), 1, 0),
    ("Q2_cold_RSS_MB", _q(("Q2", "cold"), 1), 1024, 1),
    ("Q2_warm_ms", _q(("Q2", "warm"), 0), 1, 1),
    ("Q2_warm_RSS_MB", _q(("Q2", "warm"), 1), 1024, 1),
    ("R1_cold_ms", _q(("R1", "cold"), 0), 1, 0),
    ("R1_warm_ms", _q(("R1", "warm"), 0), 1, 1),
]


def cross(hosts, title):
    """Per lookback: each column's mean over hosts and its range per arm; each
    v6 arm over v5 (v5 = mean of v5a and v5b on the same host; for the cycle
    columns, v5 over the same samples), the A-vs-A floor |v5a - v5b| / v5,
    and v6carry against v6main and v6cc, each as mean [min, max] over hosts.
    For the cycle columns the floor is over each v6 arm's own cycle samples;
    the cell shows the largest of those over the v6 arms, per host. A host
    given with --until contributes no query columns."""
    def val(h, arm, col):
        out, qs, _ = h
        r = out.get(arm)
        if r is None:
            return None
        x = col[1](r, {} if h[2] else qs.get(arm, {}))
        return None if x is None else x / col[2]

    def v5val(h, lb, col, arm):
        if col[0].startswith("cycle_"):
            c = (h[0].get(arm) or {}).get("cyc")
            if not c:
                return None, None
            return (c["v5_mean"] if col[0] == "cycle_alloc_mean_MB" else c["v5_max"]) / col[2], None
        a, b = val(h, f"v5a-{lb}", col), val(h, f"v5b-{lb}", col)
        if a is None or b is None or a + b <= 0:
            return None, None
        return (a + b) / 2, abs(a - b) / ((a + b) / 2)

    def agg(xs):
        xs = [x for x in xs if x is not None]
        return (st.mean(xs), min(xs), max(xs)) if xs else None

    def cell(a, d):
        return "-" if a is None else f"{a[0]:.{d}f} [{a[1]:.{d}f}, {a[2]:.{d}f}]"

    print(f"== {title} (mean [min, max] over the hosts given)")
    for lb in ("15m", "4h"):
        present = sorted({v_of(a) for h in hosts for a in h[0] if lb_of(a) == lb},
                         key=lambda v: ("v5a", "v5b") .index(v) if v in ("v5a", "v5b") else 2 + V6.index(v))
        if not present:
            continue
        v6s = [v for v in present if v.startswith("v6")]
        pairs = [(a, b) for a, b in (("v6carry", "v6main"), ("v6carry", "v6cc"), ("v6cc", "v6main"), ("v6fix", "v6main")) if a in v6s and b in v6s]
        print(f"-- lookback {lb}: arms")
        print(f"{'column':20} " + " ".join(f"{a:>22}" for a in present))
        for col in COLS:
            cells = [cell(agg(val(h, f"{v}-{lb}", col) for h in hosts), col[3]) for v in present]
            print(f"{col[0]:20} " + " ".join(f"{c:>22}" for c in cells))
        print(f"-- lookback {lb}: ratios")
        heads = [f"{v}/v5" for v in v6s] + ["|v5a-v5b|/v5"] + [f"{a}/{b}" for a, b in pairs]
        print(f"{'column':20} " + " ".join(f"{x:>20}" for x in heads))
        for col in COLS:
            cells = []
            for v in v6s:
                rs = []
                for h in hosts:
                    x = val(h, f"{v}-{lb}", col)
                    v5, _ = v5val(h, lb, col, f"{v}-{lb}")
                    if x is not None and v5:
                        rs.append(x / v5)
                cells.append(cell(agg(rs), 2))
            if col[0].startswith("cycle_"):
                k = "floor_mean" if col[0] == "cycle_alloc_mean_MB" else "floor_max"
                fl = [max((r["cyc"][k] for a, r in h[0].items()
                           if lb_of(a) == lb and r.get("cyc")), default=None) for h in hosts]
            else:
                fl = [v5val(h, lb, col, None)[1] for h in hosts]
            cells.append(cell(agg(fl), 2))
            for a, b in pairs:
                rs = []
                for h in hosts:
                    x, y = val(h, f"{a}-{lb}", col), val(h, f"{b}-{lb}", col)
                    if x is not None and y:
                        rs.append(x / y)
                cells.append(cell(agg(rs), 2))
            print(f"{col[0]:20} " + " ".join(f"{c:>20}" for c in cells))


def main():
    hosts, names, fss = [], [], []
    until = frm = None
    for p in sys.argv[1:]:
        if p.startswith("--until="):
            until = int(p.split("=", 1)[1])
            continue
        if p.startswith("--from="):
            frm = int(p.split("=", 1)[1])
            continue
        host, out = summarise(p, until, frm)
        cut, until, frm = host["until"], None, None
        qs, bad = queries(host)
        name = f"set {host.get('set', '?')} ({host.get('host', '?')}; {','.join(f'{k}:{v}' for k, v in sorted(host['fs'].items()))})"
        names.append(name)
        hosts.append((out, qs, cut is not None))
        fss.append(host["fs"])
        print(f"== {name}" + (f"; samples to {cut} s only (--until)" if cut is not None else "")
              + (f"; steady window from {host['from']} s (--from)" if host.get("from") else ""))
        print("arm            n alloc_mean alloc_max  main   wal   shm beyondEOF(mean/max) app_mean live_mean  app/h  idx/h wbytes/h wr_ms60(mean/max) CPU-s/h RSS_MB HWM_MB")
        for arm, r in out.items():
            pm = r["parts_mean"]
            print(
                f"{arm:13} {r['n']:2} {f(r['alloc_mean']):>10} {f(r['alloc_max']):>9} {f(pm['main']):>5} {f(pm['wal']):>5} {f(pm['shm']):>5}"
                f" {f(r.get('beyond_eof_mean')):>9}/{f(r.get('beyond_eof_max')):<9} {f(r['app_mean']):>8} {f(r['live_mean'], 2):>9}"
                f" {f(r.get('app_per_h')):>6} {f(r.get('index_per_h')):>6} {f(r.get('wbytes_per_h')):>8}"
                f" {f(r.get('writer_ms60_mean'), 0, 1):>8}/{f(r.get('writer_ms60_max'), 0, 1):<8}"
                f" {f(r.get('cpu_s_per_h'), 1, 1):>7} {f(r.get('rss_mean_kb'), 1, 1024):>6} {f(r.get('hwm_kb'), 1, 1024):>6}"
            )
            if r.get("eof_check") is not None:
                print(f"    eofmap check: max |blocks - in_eof - beyond_eof| over samples {r['eof_check']} bytes")
        for lb in ("15m", "4h"):
            arms = [a for a in out if lb_of(a) == lb]
            if not arms:
                continue
            print(f"allocated MB at every sample, {lb} (beyond EOF in parentheses where nonzero):")
            print(f"  {'at_s':>6} " + " ".join(f"{a:>17}" for a in arms))
            ts = sorted({t for a in arms for t, _ in out[a]["series"]})
            ser = {a: dict(out[a]["series"]) for a in arms}
            for t in ts:
                row = []
                for a in arms:
                    x = ser[a].get(t)
                    b = out[a]["beyond_eof"].get(t, 0)
                    row.append("-" if x is None else (f"{x / MB:.1f}" + (f" ({b / MB:.1f})" if b else "")))
                print(f"  {t:>6} " + " ".join(f"{c:>17}" for c in row))
            v5s = [a for a in arms if v_of(a).startswith("v5")]
            if v5s:
                print(f"v5 -wal MB at every sample, {lb}:")
                wal = {a: dict(out[a]["wal_series"]) for a in v5s}
                for t in ts:
                    print(f"  {t:>6} " + " ".join(f"{a}={f(wal[a].get(t))}" for a in v5s))
        for arm, r in out.items():
            if "rebase_events" not in r:
                continue
            end = r.get("rebases_end")
            print(f"rebases {arm}: end counters rebases={end and end[0]} rebases_skipped={end and end[1]}")
            for at, what, trig, ms, lv, cp, why, close in r["rebase_events"]:
                print(f"    at_s={'-' if at is None else f'{at:.0f}'} {what} trigger={trig} ms={ms} live={f(lv)} copied={f(cp)} MB"
                      + (" close" if close else "") + (f" reason={why}" if why else ""))
            c = r.get("cyc")
            if c:
                print(f"    whole cycles in the steady window: {c['cycles']} from {c['lo']:.0f} to {c['hi']:.0f} s, {c['n']} samples;"
                      f" mean {c['mean'] / MB:.1f} MB (v5 {c['v5_mean'] / MB:.1f}, {c['mean'] / c['v5_mean']:.2f}x),"
                      f" max {c['max'] / MB:.1f} MB (v5 {c['v5_max'] / MB:.1f}, {c['max'] / c['v5_max']:.2f}x);"
                      f" floor |v5a-v5b|/v5 over the same samples: mean {c['floor_mean']:.3f}, max {c['floor_max']:.3f}")
            else:
                print(f"    no whole rebase cycle in the steady window (from {steady(host, lb_of(arm))} s)")
        print(f"queries (ms, peak RSS MB; warm = median of n distinct trials; Q1 = section sum | process wall;"
              f" Q1 sections excluded: {','.join(sorted(bad)) or 'none'})"
              + ("; left out of the tables across hosts (--until)" if cut is not None else ""))
        for arm in sorted(qs):
            cells = []
            for qq in ("Q1", "Q2", "R1"):
                for m in ("cold", "warm"):
                    v = qs[arm].get((qq, m))
                    if not v:
                        cells.append(f"{qq}{m[0]} -")
                        continue
                    extra = f"|{v[3]:.0f}" if qq == "Q1" else ""
                    cells.append(f"{qq}{m[0]} {v[0]:.0f}{extra}/{v[1] / 1024:.0f}{'' if v[2] else '!'}(n{v[4]})")
            print(f"  {arm:13} " + "  ".join(cells))
    cross(hosts, "across hosts")
    by = {}
    for fs, h in zip(fss, hosts):
        by.setdefault(tuple(sorted(fs.items())), []).append(h)
    if len(by) > 1:
        for k, hs in sorted(by.items()):
            cross(hs, "hosts with " + ",".join(f"{a}:{b}" for a, b in k))


if __name__ == "__main__":
    main()
