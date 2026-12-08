// Drives the writer through test-support hooks, so it needs `write` and `test-support`.
#![cfg(all(feature = "write", feature = "test-support"))]

//! Metadata written DURING a recording, ordered with the ticks and durable
//! without a finalize — what a producer needs to record an epoch change or a
//! discontinuity at the tick it happened, on an archive a kill may end.

use std::collections::BTreeMap;

use dendro::archive::{Archive, SourceMeta, WalRow};
use dendro::keys;
use dendro::segment::{EncodeContext, EncodeResult, SegmentEncoder};
use dendro::writer::Writer;

struct Never;
impl SegmentEncoder for Never {
    fn encode(&self, _ctx: &EncodeContext<'_>, _rows: &[WalRow]) -> EncodeResult {
        Ok(None)
    }
}

fn source() -> SourceMeta {
    SourceMeta {
        labels: BTreeMap::new(),
        metadata: BTreeMap::from([("kept".to_string(), "yes".to_string())]),
        clock_anchor_wall_ns: 0,
    }
}

fn row(ts: i64) -> WalRow {
    WalRow {
        stream: "s".to_string(),
        ts,
        wall_offset: 0,
        row: vec![1],
    }
}

fn patch(k: &str, v: &str) -> BTreeMap<String, String> {
    BTreeMap::from([(k.to_string(), v.to_string())])
}

#[test]
fn a_patch_lands_in_order_with_the_ticks_and_without_a_finalize() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m.dendro");
    let mut archive = Writer::create(&path, Box::new(Never)).unwrap();
    let mut w = archive.add_source(source()).unwrap();
    let id = w.source_id();

    w.wal(vec![row(1_000)]).unwrap();
    w.update_metadata(patch(keys::PRODUCER_EPOCH, "epoch-a"))
        .unwrap();
    w.wal(vec![row(2_000)]).unwrap();
    // A second key in a second patch: merged, not replaced.
    w.update_metadata(patch(keys::PRODUCER_EPOCHS, "[]"))
        .unwrap();
    // Committed, not finalized — what a kill would leave behind.
    w.sync().unwrap();

    // Seen from another connection while the writer still holds the file.
    let seen = Archive::open(&path).unwrap().source_metadata(id).unwrap();
    assert_eq!(
        seen.get(keys::PRODUCER_EPOCH).map(String::as_str),
        Some("epoch-a")
    );
    assert_eq!(
        seen.get(keys::PRODUCER_EPOCHS).map(String::as_str),
        Some("[]")
    );
    assert_eq!(
        seen.get("kept").map(String::as_str),
        Some("yes"),
        "seed keys survive a patch"
    );

    // A later patch to the same key replaces only that key.
    w.update_metadata(patch(keys::PRODUCER_EPOCH, "epoch-b"))
        .unwrap();
    archive.finalize_single(w, (2_000, 0)).unwrap();
    let after = Archive::open(&path).unwrap().source_metadata(id).unwrap();
    assert_eq!(
        after.get(keys::PRODUCER_EPOCH).map(String::as_str),
        Some("epoch-b")
    );
    assert_eq!(
        after.get(keys::PRODUCER_EPOCHS).map(String::as_str),
        Some("[]")
    );
    // The seed key, the two patched keys, and the writer session every
    // source records at insert — and nothing else.
    assert!(after.contains_key(keys::WRITER_SESSIONS));
    assert_eq!(after.len(), 4);
}

/// Metadata is not the recording: a patch whose commit cannot be written
/// is logged and skipped, and the ticks after it are unaffected.
#[test]
fn a_patch_that_cannot_land_does_not_stop_the_writer() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m.dendro");
    let faults = dendro::archive::Faults::new();
    let mut archive = Writer::create_with_faults(&path, Box::new(Never), &faults).unwrap();
    let mut w = archive.add_source(source()).unwrap();
    let id = w.source_id();
    w.sync().unwrap();
    // Every write fails, past the writer's retries, while the patch is
    // handled.
    faults.fail_from_next();
    w.update_metadata(patch("k", "v")).unwrap();
    w.sync().unwrap();
    faults.clear();
    assert!(faults.fired(), "the patch met the failing writes");
    // Still alive: the next tick commits.
    w.wal(vec![row(1_000)]).unwrap();
    w.sync().unwrap();
    drop(w);
    archive.join().unwrap();
    let db = Archive::open(&path).unwrap();
    assert!(!db.source_metadata(id).unwrap().contains_key("k"));
    assert_eq!(db.live_wal(id, "s").unwrap().len(), 1);
}
