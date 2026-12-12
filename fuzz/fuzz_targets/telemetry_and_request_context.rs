#![no_main]

use std::str::FromStr;

use libfuzzer_sys::fuzz_target;
use oracle::request_context::{Cidr, is_request_id, is_session_id, log_value};
use oracle::telemetry::{parse_batch, scrub};

fuzz_target!(|data: &[u8]| {
    let _ = parse_batch(data);
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = scrub(text);
        let _ = Cidr::from_str(text);
        let _ = is_request_id(text);
        let _ = is_session_id(text);
        let _ = log_value(text);
    }
});
