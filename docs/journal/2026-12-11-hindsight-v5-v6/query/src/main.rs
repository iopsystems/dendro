//! Gate 2's Q1 and Q2: the queries rezolus's viewer sends for its built-in
//! sections, timed through `RezReader::open_recordings` and `query_range`,
//! enumerated as `every_dashboard_and_template_query_answers_on_a_dendro_archive`
//! (rezolus src/viewer/dashboard_queries_test.rs) does, with no service and no
//! category.
//!
//!   gate2query list <file>            the sections and their queries
//!   gate2query answers <file>         one hash per query result (check 2)
//!   gate2query run <file> <arm> <set> <trial> <pos> [all|q1|q2]
//!                                     one trial: a fresh open, then every
//!                                     section's queries (q1), Q2 (q2) or
//!                                     both (all, the default), timed.
//!                                     G2Q_SKIP=route,route leaves those
//!                                     sections out of q1 (one that ran the
//!                                     process out of memory).
//!   gate2query series <file> <tag> <metric>...
//!                                     label sets per kind and distinct
//!                                     values per label key, per metric.
//!
//! Copied from Gate 2's harness (2026-11-18-single-file-log-container/gate2/
//! query) with the q1/q2 selector and G2Q_SKIP added, so each query's peak
//! RSS is its own process's.

use std::path::Path;
use std::time::Instant;

use dashboard::dashboard::{build_template_context, render_section};
use dashboard::source_templates::embedded_dashboard_template;
use metriken_query::MetricsSource;
use metriken_storage::BufferPool;

const Q2: &str = "histogram_quantiles([0.5, 0.9, 0.99, 0.999], scheduler_runqueue_latency)";

/// `default_cache_size_bytes()` (rezolus src/viewer/state.rs) without the
/// cgroup limit: an eighth of physical memory, clamped to 500 MiB..8 GiB.
fn cache_bytes() -> usize {
    let phys = unsafe { libc::sysconf(libc::_SC_PHYS_PAGES) as usize * libc::sysconf(libc::_SC_PAGESIZE) as usize };
    (phys / 8).clamp(500 * 1024 * 1024, 8 * 1024 * 1024 * 1024)
}

fn open(path: &Path) -> Box<dyn MetricsSource> {
    let recs = rez::reader::RezReader::open_recordings(path, BufferPool::new(cache_bytes())).expect("open_recordings");
    Box::new(recs.into_iter().next().expect("a recording").1)
}

fn collect(v: &serde_json::Value, out: &mut Vec<(String, bool)>) {
    match v {
        serde_json::Value::Object(map) => {
            let hist = map.get("opts").and_then(|o| o.get("type")).and_then(|t| t.as_str()) == Some("histogram");
            for key in ["promql_query", "promql_query_total", "promql_query_experiment"] {
                if let Some(q) = map.get(key).and_then(|q| q.as_str()) {
                    out.push((q.to_string(), hist));
                }
            }
            for c in map.values() {
                collect(c, out);
            }
        }
        serde_json::Value::Array(items) => items.iter().for_each(|c| collect(c, out)),
        _ => {}
    }
}

/// The viewer with no cgroup selected: the `name!~"__SELECTED_CGROUPS__"`
/// matcher is removed; a query still holding the placeholder is not sent.
fn as_sent(q: &str) -> Option<String> {
    let m = "name!~\"__SELECTED_CGROUPS__\"";
    let q = q
        .replace(&format!("{{{m}}}"), "")
        .replace(&format!(", {m}"), "")
        .replace(&format!(",{m}"), "")
        .replace(&format!("{m}, "), "")
        .replace(&format!("{m},"), "");
    (!q.contains("__SELECTED_CGROUPS__")).then_some(q)
}

/// (section route, the queries it sends, in order) for every section.
fn sections(data: &dyn MetricsSource) -> (Vec<(String, Vec<String>)>, Vec<String>) {
    let ctx = build_template_context(embedded_dashboard_template(), None, &[], None, &[]);
    let mut out = Vec::new();
    let mut empty = Vec::new();
    for s in &ctx.sections {
        let mut uses = Vec::new();
        if let Some(r) = render_section(data, &s.route, &ctx) {
            assert!(r.error.is_none(), "{}: {:?}", s.route, r.error);
            collect(&serde_json::to_value(&r.view).unwrap(), &mut uses);
        }
        let mut qs = Vec::new();
        for (q, hist) in uses {
            let forms = if hist {
                vec![format!("histogram_quantiles([0.5, 0.9, 0.99], {q})"), format!("histogram_heatmap({q})")]
            } else {
                vec![q]
            };
            qs.extend(forms.into_iter().filter_map(|f| as_sent(&f)));
        }
        if qs.is_empty() {
            empty.push(s.route.clone());
        } else {
            out.push((s.route.clone(), qs));
        }
    }
    (out, empty)
}

fn range(data: &dyn MetricsSource) -> (f64, f64) {
    data.time_range().expect("a time range")
}

fn fnv(b: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &x in b {
        h ^= x as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let path = Path::new(&a[2]);
    match a[1].as_str() {
        "list" => {
            let data = open(path);
            let (secs, empty) = sections(data.as_ref());
            println!("cache_bytes {}", cache_bytes());
            println!("range {:?}", range(data.as_ref()));
            for (r, qs) in &secs {
                for q in qs {
                    println!("query {r}\t{q}");
                }
            }
            for r in empty {
                println!("no-queries {r}");
            }
        }
        "answers" => {
            let data = open(path);
            let (start, end) = range(data.as_ref());
            let (secs, _) = sections(data.as_ref());
            let mut all: Vec<String> = secs.into_iter().flat_map(|s| s.1).collect();
            all.push(Q2.to_string());
            all.sort();
            all.dedup();
            for q in all {
                // Canonical: JSON with object keys sorted (serde_json's map is
                // ordered) and every array sorted, since a series' labels and
                // the order of series come from hash maps.
                let s = match data.query_range(&q, start, end, 1.0) {
                    Ok(r) => canonical(serde_json::to_value(&r).unwrap()).to_string(),
                    Err(e) => format!("error {e}"),
                };
                println!("answer {:016x} {}\t{q}", fnv(s.as_bytes()), s.len());
            }
        }
        "run" => {
            let (arm, set, trial, pos) = (&a[3], &a[4], &a[5], &a[6]);
            let what = a.get(7).map(String::as_str).unwrap_or("all");
            let skip: Vec<String> = std::env::var("G2Q_SKIP")
                .unwrap_or_default()
                .split(',')
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect();
            let t0 = Instant::now();
            let data = open(path);
            let open_ms = t0.elapsed().as_secs_f64() * 1e3;
            let (start, end) = range(data.as_ref());
            if what == "q2" {
                println!("RESULT crit=open set={set} trial={trial} pos={pos} arm={arm} what=q2 open_ms={open_ms:.3}");
            }
            let secs = if what == "q2" { Vec::new() } else { sections(data.as_ref()).0 };
            let mut total = 0.0;
            for (route, qs) in secs.iter().filter(|(r, _)| !skip.contains(r)) {
                println!("RESULT crit=Q1start arm={arm} trial={trial} section={route}");
                let t = Instant::now();
                for q in qs {
                    let _ = data.query_range(q, start, end, 1.0);
                }
                let ms = t.elapsed().as_secs_f64() * 1e3;
                total += ms;
                println!("RESULT crit=Q1 set={set} trial={trial} pos={pos} arm={arm} section={route} queries={} ms={ms:.3}", qs.len());
            }
            if what == "q2" {
                return;
            }
            println!("RESULT crit=Q1 set={set} trial={trial} pos={pos} arm={arm} section=TOTAL ms={total:.3} open_ms={open_ms:.3} skipped={}", skip.join(","));
            if what == "q1" {
                return;
            }
            let t = Instant::now();
            let r = data.query_range(Q2, start, end, 1.0);
            let ms = t.elapsed().as_secs_f64() * 1e3;
            println!("RESULT crit=Q2 set={set} trial={trial} pos={pos} arm={arm} ms={ms:.3} ok={}", r.is_ok());
        }
        "series" => {
            // The series identity churn: per metric, the label sets the
            // archive lists for each kind, the distinct values of each label
            // key, and the time range they cover.
            let tag = &a[3];
            let data = open(path);
            let (start, end) = range(data.as_ref());
            for m in &a[4..] {
                let c = data.counter_labels(m).len();
                let g = data.gauge_labels(m).len();
                let h = data.histogram_labels(m).len();
                let gh = data.gauge_histogram_labels(m).len();
                let keys: Vec<String> = data
                    .label_values_by_key(m)
                    .iter()
                    .map(|(k, v)| format!("{k}:{}", v.len()))
                    .collect();
                println!(
                    "RESULT crit=series tag={tag} metric={m} counter={c} gauge={g} histogram={h} gauge_histogram={gh} total={} start_s={start:.0} end_s={end:.0} span_s={:.0} distinct={}",
                    c + g + h + gh,
                    end - start,
                    keys.join(",")
                );
            }
        }
        _ => panic!("unknown command"),
    }
}

fn canonical(v: serde_json::Value) -> serde_json::Value {
    match v {
        serde_json::Value::Array(items) => {
            let mut items: Vec<serde_json::Value> = items.into_iter().map(canonical).collect();
            items.sort_by_key(|x| x.to_string());
            serde_json::Value::Array(items)
        }
        serde_json::Value::Object(m) => {
            serde_json::Value::Object(m.into_iter().map(|(k, v)| (k, canonical(v))).collect())
        }
        // Ten significant digits: a sum over series is taken in hash order,
        // so its last bits differ from run to run.
        serde_json::Value::Number(n) => match n.as_f64() {
            Some(f) if !n.is_i64() && !n.is_u64() => serde_json::Value::String(format!("{f:.9e}")),
            _ => serde_json::Value::Number(n),
        },
        other => other,
    }
}
