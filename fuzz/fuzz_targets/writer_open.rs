//! `ArchiveMut::open` on a mutated file. It must refuse the file, leaving
//! it unchanged, or open it and, once dropped, leave every row that
//! `Archive::open` read before it as it was. An unmutated file must open
//! and read back what its writer wrote.
#![no_main]
use libfuzzer_sys::fuzz_target;

use dendro::archive::{Archive, ArchiveMut};

fuzz_target!(|data: &[u8]| {
    let Some((seed, rest)) = dendro_fuzz::split(data) else {
        return;
    };
    let file = dendro_fuzz::mutated(seed, rest);
    let dir = tempfile::tempdir_in(dendro_fuzz::scratch()).expect("tempdir");
    let path = dir.path().join("a.dendro");
    std::fs::write(&path, &file).expect("write input");

    let before = dendro_fuzz::ok(Archive::open(&path)).map(|db| dendro_fuzz::read_all(&db));
    match ArchiveMut::open(&path) {
        Ok(db) => drop(db),
        Err(e) if file == seed.bytes => panic!("a valid file was refused: {e:?}"),
        Err(e) => {
            dendro_fuzz::check_error(&e);
            assert_eq!(
                std::fs::read(&path).expect("read back"),
                file,
                "a refused writer open changed the file"
            );
            return;
        }
    }
    let Some(before) = before else {
        assert!(file != seed.bytes, "a valid file failed to open");
        return;
    };
    let after = Archive::open(&path)
        .map(|db| dendro_fuzz::read_all(&db))
        .unwrap_or_else(|e| {
            panic!("a file a reader opened no longer opens after a writer's open: {e:?}")
        });
    for (key, value) in &before {
        if value.is_some() {
            assert_eq!(
                Some(value),
                after.get(key),
                "a writer's open changed {key}, which a reader read before"
            );
        }
    }
    if file == seed.bytes {
        dendro_fuzz::check_seed(seed, &after);
    }
});
