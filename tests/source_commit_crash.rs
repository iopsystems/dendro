#![cfg(all(feature = "write", feature = "test-support"))]
//! `Writer::add_source` and `Writer::resume_source` are each one commit
//! (FORMAT-v6.md §6): a crash at any of the writer's calls leaves the file
//! holding every effect of the call or none.

use std::collections::BTreeMap;
use std::path::Path;

use dendro::archive::{Archive, Faults, SourceMeta, SourceRow, WalRow};
use dendro::segment::{EncodeContext, EncodeResult, SegmentEncoder};
use dendro::writer::Writer;

struct Never;

impl SegmentEncoder for Never {
    fn encode(&self, _ctx: &EncodeContext<'_>, _rows: &[WalRow]) -> EncodeResult {
        Ok(None)
    }
}

fn meta() -> SourceMeta {
    SourceMeta {
        labels: BTreeMap::from([("host".to_string(), "a".to_string())]),
        metadata: BTreeMap::new(),
        clock_anchor_wall_ns: 1_000,
    }
}

fn sources(path: &Path) -> Vec<SourceRow> {
    Archive::open(path).unwrap().read_sources().unwrap()
}

/// Each crash point to try: every call a successful run makes, with a write
/// that lands none, one byte or 40 bytes of its record.
fn crash_points(calls: u64) -> Vec<(u64, Option<usize>)> {
    (1..=calls)
        .flat_map(|k| [(k, None), (k, Some(1)), (k, Some(40))])
        .collect()
}

/// How many writer calls a successful `add_source` makes.
fn add_source_calls(dir: &Path) -> u64 {
    let path = dir.join("count.dendro");
    let faults = Faults::new();
    let mut w = Writer::create_with_faults(&path, Box::new(Never), &faults).unwrap();
    let before = faults.calls();
    let s = w.add_source(meta()).unwrap();
    let calls = faults.calls() - before;
    drop(s);
    w.join().unwrap();
    calls
}

#[test]
fn a_crash_inside_add_source_leaves_the_source_whole_or_absent() {
    let dir = tempfile::tempdir().unwrap();
    let calls = add_source_calls(dir.path());
    assert!(calls >= 2, "add_source made {calls} calls");
    let (mut absent, mut whole) = (0, 0);
    for (k, short) in crash_points(calls) {
        let path = dir.path().join(format!("a-{k}-{short:?}.dendro"));
        let faults = Faults::new();
        let mut w = Writer::create_with_faults(&path, Box::new(Never), &faults).unwrap();
        faults.crash_in(k, short);
        let added = w.add_source(meta());
        assert!(faults.fired(), "call {k} did not fire");
        drop(added);
        let _ = w.join();
        match sources(&path).as_slice() {
            [] => absent += 1,
            [s] => {
                assert!(
                    s.heartbeat_interval_ns.is_some() && s.heartbeat == Some(1),
                    "crash at call {k} ({short:?}): the source is there without its \
                     heartbeat: {s:?}"
                );
                assert!(
                    s.meta.metadata.contains_key(dendro::keys::WRITER_SESSIONS),
                    "crash at call {k} ({short:?}): no session entry: {s:?}"
                );
                whole += 1;
            }
            more => panic!("crash at call {k}: {} sources", more.len()),
        }
    }
    // A crash before the record lands loses it, and one after keeps it, so
    // both outcomes occur.
    assert!(absent > 0 && whole > 0, "absent {absent}, whole {whole}");
}

/// A finished archive holding one complete source, and that source.
fn finished(path: &Path) -> SourceRow {
    let mut w = Writer::create(path, Box::new(Never)).unwrap();
    let s = w.add_source(meta()).unwrap();
    s.finalize((2_000, 0)).unwrap();
    w.join().unwrap();
    let row = sources(path).remove(0);
    assert!(row.complete);
    row
}

#[test]
fn a_crash_inside_resume_source_leaves_the_resume_whole_or_absent() {
    let dir = tempfile::tempdir().unwrap();
    let calls = {
        let path = dir.path().join("count.dendro");
        let before_row = finished(&path);
        let faults = Faults::new();
        let mut w = Writer::open_with_faults(&path, Box::new(Never), &faults).unwrap();
        let before = faults.calls();
        let (s, _) = w.resume_source(before_row.id, 10_000).unwrap();
        let calls = faults.calls() - before;
        drop(s);
        w.join().unwrap();
        calls
    };
    assert!(calls >= 2, "resume_source made {calls} calls");
    let (mut absent, mut whole) = (0, 0);
    for (k, short) in crash_points(calls) {
        let path = dir.path().join(format!("r-{k}-{short:?}.dendro"));
        let before = finished(&path);
        let faults = Faults::new();
        let mut w = Writer::open_with_faults(&path, Box::new(Never), &faults).unwrap();
        faults.crash_in(k, short);
        let resumed = w.resume_source(before.id, 10_000);
        assert!(faults.fired(), "call {k} did not fire");
        drop(resumed);
        let _ = w.join();
        let after = sources(&path).remove(0);
        if after == before {
            absent += 1;
            continue;
        }
        let sessions = |r: &SourceRow| r.meta.metadata.get(dendro::keys::WRITER_SESSIONS).cloned();
        assert!(
            !after.complete
                && sessions(&after) != sessions(&before)
                && after.heartbeat > before.heartbeat,
            "crash at call {k} ({short:?}) left part of the resume:\nbefore {before:?}\nafter \
             {after:?}"
        );
        whole += 1;
    }
    assert!(absent > 0 && whole > 0, "absent {absent}, whole {whole}");
}
