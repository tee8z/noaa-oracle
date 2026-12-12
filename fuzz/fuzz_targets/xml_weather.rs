#![no_main]

use daemon::{CurrentWeather, Dwml, ObservationData, parse_xml};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(xml) = std::str::from_utf8(data) {
        let _ = parse_xml::<Dwml>(xml);
        if let Ok(obs) = parse_xml::<ObservationData>(xml) {
            for metar in obs.data.metar {
                let _ = CurrentWeather::try_from(metar);
            }
        }
    }
});
