//! `verify`, at both depths, on arbitrary bytes opened in memory.
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Some(db) = dendro_fuzz::ok(dendro::archive::Archive::open_bytes(data.to_vec())) {
        dendro_fuzz::verify_all(&db);
    }
});
