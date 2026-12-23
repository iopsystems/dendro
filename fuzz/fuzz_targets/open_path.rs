//! `Archive::open` on arbitrary bytes in a file, then a read of everything
//! the catalog lists. Input with the compact region tag is written as the
//! region file it expands to (`dendro_fuzz::region_pieces`).
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let path = dendro_fuzz::scratch().join("in.dendro");
    dendro_fuzz::write_image(&path, data);
    if let Some(db) = dendro_fuzz::ok(dendro::archive::Archive::open(&path)) {
        dendro_fuzz::read_all(&db);
    }
});
