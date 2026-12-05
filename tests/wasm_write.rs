//! Writing an archive in memory on `wasm32-unknown-unknown`, as a browser
//! build converting an older recording does: `create_in_memory`, rows, then
//! `serialize`. Run with
//! `wasm-pack test --node -- --no-default-features --features archive,wasm-js --test wasm_write`
//! (and without `wasm-js`, which must not panic either).
#![cfg(all(target_family = "wasm", target_os = "unknown", feature = "archive"))]

use std::collections::BTreeMap;

use dendro::archive::{Archive, ArchiveMut, SourceMeta, WalRow};
use wasm_bindgen_test::*;

#[wasm_bindgen_test]
fn an_in_memory_archive_serializes_and_reopens() {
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
    let bytes = db.serialize().unwrap();
    let back = Archive::open_bytes(bytes).unwrap();
    assert_eq!(back.live_wal(id, "s").unwrap().len(), 1);
    // Read by the caller of this test across two runs: with `wasm-js` the
    // lineage differs between runs.
    console_log!("lineage {:02x?}", back.lineage_uuid());
    console_log!("uuid {}", back.mint_uuid().unwrap());
}
