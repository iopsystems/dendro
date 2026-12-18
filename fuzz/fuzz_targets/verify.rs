//! `verify`, at both depths, on arbitrary bytes opened in memory. Input
//! with the compact region tag is expanded to a region file first
//! (`dendro_fuzz::region_pieces`).
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let file = dendro_fuzz::image(data).into_owned();
    if let Some(db) = dendro_fuzz::ok(dendro::archive::Archive::open_bytes(file)) {
        dendro_fuzz::verify_all(&db);
    }
});
