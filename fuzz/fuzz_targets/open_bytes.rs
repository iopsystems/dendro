//! `Archive::open_bytes` on arbitrary bytes, then a read of everything the
//! catalog lists.
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Some(db) = dendro_fuzz::ok(dendro::archive::Archive::open_bytes(data.to_vec())) {
        dendro_fuzz::read_all(&db);
    }
});
