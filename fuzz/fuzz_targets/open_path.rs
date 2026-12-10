//! `Archive::open` on arbitrary bytes in a file, then a read of everything
//! the catalog lists.
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let path = dendro_fuzz::scratch().join("in.dendro");
    let _ = std::fs::remove_file(&path);
    std::fs::write(&path, data).expect("write input");
    if let Some(db) = dendro_fuzz::ok(dendro::archive::Archive::open(&path)) {
        dendro_fuzz::read_all(&db);
    }
});
