#![no_main]

use libfuzzer_sys::fuzz_target;
use oracle::auth::fuzz_nip98_auth;
use oracle::publication::fuzz_ws_bytes;

fuzz_target!(|data: &[u8]| {
    fuzz_ws_bytes(data);
    fuzz_nip98_auth(data);
});
