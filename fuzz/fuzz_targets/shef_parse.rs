#![no_main]

use libfuzzer_sys::fuzz_target;
use time::OffsetDateTime;

fuzz_target!(|data: &[u8]| {
    if let Ok(text) = std::str::from_utf8(data) {
        let issued = OffsetDateTime::from_unix_timestamp(1_760_000_000).unwrap();
        let _ = noaa_oracle_core::shef::parse(text, issued);
        let _ = noaa_oracle_core::shef::catalog_aliases(text);
    }
});
