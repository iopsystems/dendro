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
        "log_bytes",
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
    #[cfg(feature = "test-support")]
    a_rebase_at_close_that_took_effect_reports_ran();
}

/// A rebase at close whose directory sync after the rename fails, or whose
/// `Superseded` append fails (not reported), replaced the archive: its
/// close line says "ran" and `rebases_skipped` stays 0. One before the rename says
/// "skipped". Part of the one test above, since the variable is
/// process-wide.
#[cfg(feature = "test-support")]
fn a_rebase_at_close_that_took_effect_reports_ran() {
    use dendro::archive::{Archive, Faults, SegmentMeta};
    let mut ran_after_rename = 0;
    let mut skipped = 0;
    for k in 1..200u64 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("r.dendro");
        let faults = Faults::new();
        let mut db = ArchiveMut::create_with_faults(&path, &faults).unwrap();
        let id = db
            .insert_source(&SourceMeta {
                labels: BTreeMap::new(),
                metadata: BTreeMap::new(),
                clock_anchor_wall_ns: 0,
            })
            .unwrap();
        for seq in 1..=8u64 {
            let ts = seq as i64;
            let meta = SegmentMeta {
                rows: 1,
                first_ts: ts,
                last_ts: ts,
            };
            db.insert_segment(id, "s", seq, &meta, &vec![seq as u8; 256 << 10])
                .unwrap();
        }
        db.evict_before(id, 8).unwrap();
        db.mark_complete(id).unwrap();
        db.reclaim().unwrap();
        let old = db.file_uuid();
        faults.fail_in(k);
        drop(db);
        let fired = faults.fired();
        let text = std::fs::read_to_string(dir.path().join("r.dendro.space-stats")).unwrap();
        let v: serde_json::Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
        let replaced = Archive::open(&path).unwrap().file_uuid() != old;
        if !fired {
            assert_eq!(v["rebase"], "ran", "{v}");
            break;
        }
        if replaced {
            assert_eq!(v["rebase"], "ran", "k={k}: {v}");
            assert_eq!(v["rebases_skipped"], 0, "k={k}: {v}");
            ran_after_rename += 1;
        } else {
            assert_eq!(v["rebase"], "skipped", "k={k}: {v}");
            skipped += 1;
        }
    }
    assert!(ran_after_rename >= 1, "no failure fell after the rename");
    assert!(skipped >= 1, "no failure fell before the rename");
}
