#![no_main]

use libfuzzer_sys::fuzz_target;
use oracle::calendar::Calendar;
use oracle::file_access::ParquetFileName;

fuzz_target!(|data: &[u8]| {
    if let Ok(text) = std::str::from_utf8(data) {
        if let Ok(parsed) = ParquetFileName::parse(text) {
            let rendered = parsed.to_string();
            let reparsed = ParquetFileName::parse(&rendered)
                .expect("valid ParquetFileName must round-trip through Display");
            assert_eq!(parsed, reparsed);
        }
        let _ = Calendar::from_zone_name(text);
    }
});
