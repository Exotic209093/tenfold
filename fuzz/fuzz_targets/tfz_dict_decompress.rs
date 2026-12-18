#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    tenfold_fuzz::tfz_dict_decompress(data);
});
