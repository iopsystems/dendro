//! `Archive::open_bytes` of a v5 image converts it in memory
//! (FORMAT-v6.md §12.4, §14.3), natively and on `wasm32-unknown-unknown`
//! with and without `wasm-js`. The image is
//! `tests/fixtures/v5-dendro-0.8.3.dendro`, made by `tools/old-format-helper`
//! (dendro 0.8.3):
//!
//! ```text
//! old-format-helper 083 create v5-dendro-0.8.3.dendro --sources 1 --streams 2
//! old-format-helper 083 write v5-dendro-0.8.3.dendro --ticks 7 --seal-every 3 --finish
//! ```
//!
//! so it holds one finished source with streams `s0` and `s1`, ticks 1 to
//! 6 sealed into two segments per stream and tick 7 live, each row's
//! payload `1:<stream>:<ts>`. On wasm32 it runs under Node.js:
//!
//! ```text
//! CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUNNER=wasm-bindgen-test-runner \
//!   cargo test --target wasm32-unknown-unknown --no-default-features \
//!   --features archive,read-v5 --test open_bytes_v5
//! ```
#![cfg(feature = "read-v5")]

use dendro::archive::Archive;

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
use wasm_bindgen_test::wasm_bindgen_test as test;

const IMAGE: &[u8] = include_bytes!("fixtures/v5-dendro-0.8.3.dendro");

#[test]
fn a_v5_image_opens_as_a_v6_copy() {
    let db = Archive::open_bytes(IMAGE.to_vec()).unwrap();
    assert_eq!(db.converted_from(), Some(5));
    assert_eq!(db.schema_version().unwrap(), 6);
    let sources = db.read_sources().unwrap();
    assert_eq!(sources.len(), 1);
    assert!(sources[0].complete);
    for stream in ["s0", "s1"] {
        let segments = db.read_segment_meta(1, stream).unwrap();
        assert_eq!(segments.len(), 2, "{stream}");
        assert_eq!(segments.iter().map(|(_, m)| m.rows).sum::<u64>(), 6);
        assert_eq!(segments.last().unwrap().1.last_ts, 6);
        for (seq, _) in &segments {
            let bytes = db.read_segment_bytes(1, stream, *seq).unwrap().unwrap();
            assert_eq!(&bytes[..4], b"PAR1", "{stream} segment {seq}");
        }
        let live = db.live_wal(1, stream).unwrap();
        assert_eq!(live.len(), 1, "{stream}");
        assert_eq!(live[0].ts, 7);
        assert_eq!(live[0].row, format!("1:{stream}:7").into_bytes());
    }
    // The converted image serializes and reopens as an ordinary v6 image.
    let again = Archive::open_bytes(db.serialize().unwrap()).unwrap();
    assert_eq!(again.converted_from(), None);
    assert_eq!(
        again.live_wal(1, "s0").unwrap(),
        db.live_wal(1, "s0").unwrap()
    );
}
