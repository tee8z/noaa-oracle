#![no_main]

use std::collections::HashMap;

use daemon::utils::{decompress_gzip_limited, redact};
use daemon::{
    CurrentWeather, Dwml, Forecast, Observation, ObservationData, WeatherForecast, parse_xml,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = decompress_gzip_limited(data, 64 * 1024);
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = redact(text);
        if let Ok(mut dwml) = parse_xml::<Dwml>(text) {
            for location in &mut dwml.data.location {
                location.station_id.get_or_insert_with(|| "KDEN".to_owned());
            }
            if let Ok(grouped) = HashMap::<String, Vec<WeatherForecast>>::try_from(dwml) {
                for forecasts in grouped.into_values() {
                    for wf in forecasts {
                        let _ = Forecast::try_from(wf);
                    }
                }
            }
        }
        if let Ok(obs) = parse_xml::<ObservationData>(text) {
            for metar in obs.data.metar {
                if let Ok(cw) = CurrentWeather::try_from(metar) {
                    let _ = Observation::try_from(cw);
                }
            }
        }
    }
});
