//! Writing an archive in memory on `wasm32-unknown-unknown`, as a browser
//! build converting an older recording does: `create_in_memory`, rows, then
//! `serialize`. Run under Node.js with wasm-bindgen-test-runner, with and
//! without `wasm-js` (which must not panic either):
//!
//! ```text
//! CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUNNER=wasm-bindgen-test-runner \
//!   cargo test --target wasm32-unknown-unknown --no-default-features \
//!   --features archive,wasm-js --test wasm_write
//! ```
//!
//! `wasm-pack test` does not work here: it builds the library's unit tests
//! for wasm too, and they use proptest, which does not build there.
#![cfg(all(target_family = "wasm", target_os = "unknown", feature = "archive"))]

use std::collections::BTreeMap;

use dendro::archive::{Archive, ArchiveMut, SourceMeta, WalRow};
use wasm_bindgen_test::*;

/// An in-memory archive with one row and one document, serialized and
/// opened again.
fn written() -> Archive {
    let mut db = ArchiveMut::create_in_memory().unwrap();
    let id = db
        .insert_source(&SourceMeta {
            labels: BTreeMap::from([("source".to_string(), "a".to_string())]),
            metadata: BTreeMap::new(),
            clock_anchor_wall_ns: 0,
        })
        .unwrap();
    db.insert_wal_rows(
        id,
        &[WalRow {
            stream: "s".to_string(),
            ts: 1,
            wall_offset: 0,
            row: vec![7],
        }],
    )
    .unwrap();
    db.put_document("k", "n", "v1", "{}").unwrap();
    let back = Archive::open_bytes(db.serialize().unwrap()).unwrap();
    assert_eq!(back.live_wal(id, "s").unwrap().len(), 1);
    back
}

#[wasm_bindgen_test]
fn an_in_memory_archive_serializes_and_reopens() {
    let a = written();
    let b = written();
    let created = a.document("k", "n").unwrap().unwrap().created_wall_ns;
    if cfg!(feature = "wasm-js") {
        // `crypto.getRandomValues` and `Date.now()`.
        assert_ne!(a.lineage_uuid(), b.lineage_uuid());
        assert_ne!(created, 0);
    } else {
        // No clock on this target without the feature.
        assert_eq!(created, 0);
    }
    // Without `wasm-js` these repeat between runs, which one run cannot
    // show: compare the output of two runs.
    console_log!("lineage {:02x?}", a.lineage_uuid());
    console_log!("uuid {}", a.mint_uuid().unwrap());
}

/// `snapshot_into` writes a file, which this target cannot: an error, not a
/// panic.
#[wasm_bindgen_test]
fn a_snapshot_into_a_path_is_an_error() {
    let a = written();
    assert!(a
        .snapshot_into(std::path::Path::new("copy.dendro"))
        .is_err());
}
