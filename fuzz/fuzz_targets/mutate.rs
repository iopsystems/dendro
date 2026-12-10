//! A valid file a writer session built (the first input byte picks the
//! session), mutated by the rest of the input, then opened in memory and
//! by path, read in full and verified. An unmutated file must read back
//! what its writer wrote.
#![no_main]
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Some((seed, rest)) = dendro_fuzz::split(data) else {
        return;
    };
    let file = dendro_fuzz::mutated(seed, rest);
    let in_memory = dendro_fuzz::exercise_bytes(&file);
    let by_path = dendro_fuzz::exercise_path(&file);
    assert_eq!(
        in_memory, by_path,
        "open_bytes and open read different archives"
    );
    if file == seed.bytes {
        dendro_fuzz::check_seed(seed, &in_memory.expect("a valid file failed to open"));
    }
});
