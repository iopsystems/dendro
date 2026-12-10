//! The v6 I/O simulation driven by fuzz bytes (`dendro::sim::run_fuzz`,
//! which says what each byte chooses). A violated invariant panics with
//! the violations.

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Err(f) = dendro::sim::run_fuzz(data) {
        panic!("{f}");
    }
});
