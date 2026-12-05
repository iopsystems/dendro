//! `DENDRO_SPACE_STATS=1` (the instrumentation Gate 2's criterion S2
//! reads): a writing handle appends a JSON line of FORMAT-v6.md §10.7's
//! fields to `<path>.space-stats` when it closes. The variable is
//! process-wide, so this is a test binary of its own.

#![cfg(feature = "write")]

use std::collections::BTreeMap;

use dendro::archive::{ArchiveMut, SourceMeta, WalRow};

#[test]
fn the_close_line_holds_the_space_fields() {
    // SAFETY: this binary's only test sets it before any thread reads it.
    unsafe { std::env::set_var("DENDRO_SPACE_STATS", "1") };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("s.dendro");
    let mut db = ArchiveMut::create(&path).unwrap();
    let id = db
        .insert_source(&SourceMeta {
            labels: BTreeMap::new(),
            metadata: BTreeMap::new(),
            clock_anchor_wall_ns: 0,
        })
        .unwrap();
    db.insert_wal_rows(
        id,
        &[WalRow {
            stream: "s".into(),
            ts: 42,
            wall_offset: 0,
            row: vec![1; 8],
        }],
    )
    .unwrap();
    drop(db);
    let text = std::fs::read_to_string(dir.path().join("s.dendro.space-stats")).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 1, "{text}");
    let v: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    for key in [
        "wall_ms",
        "apparent_bytes",
        "allocated_bytes",
        "live_bytes",
        "wal_record_bytes",
        "oldest_wal_record_ts",
        "awaiting_index_bytes",
        "dead_bytes",
        "punched_bytes",
        "punchable_bytes",
        "last_commit_punchable_increase",
        "preallocations_refused",
        "punches_refused",
        "rebases",
        "rebases_skipped",
    ] {
        assert!(v.get(key).is_some(), "{key} missing from {v}");
    }
    assert_eq!(v["format"], 6);
    assert_eq!(v["close"], true);
    assert_eq!(v["rebase"], "not due");
    assert_eq!(v["newest_ts"], 42);
    assert_eq!(v["oldest_wal_record_ts"], 42);
}
