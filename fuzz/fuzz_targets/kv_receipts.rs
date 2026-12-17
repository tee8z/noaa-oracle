#![no_main]

use libfuzzer_sys::fuzz_target;
use oracle::weather_data::{
    fuzz_acis_receipt, fuzz_coverage_receipt, fuzz_forecast_display_quality, fuzz_forecast_quality,
    fuzz_mrms_receipt, fuzz_shef_receipt,
};

fuzz_target!(|data: &[u8]| {
    if let Ok(json) = std::str::from_utf8(data) {
        fuzz_coverage_receipt(json);
        fuzz_shef_receipt(json);
        fuzz_mrms_receipt(json);
        fuzz_acis_receipt(json);
        fuzz_forecast_quality(json);
        fuzz_forecast_display_quality(json);
    }
});
