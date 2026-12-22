use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use flate2::{Compression, write::GzEncoder};
use noaa_oracle_core::mrms::MrmsDomain;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::Write;
use time::macros::datetime;

const END: OffsetDateTime = datetime!(2026-01-17 06:00 UTC);

fn hash(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn final_hour() -> Value {
    // Synthetic 2 x 2 GRIB2 constant field at 42 N, 88 W with 25.4 mm
    // accumulated in the hour ending 2026-01-17 06:00 UTC.
    let body = "H4sIAAAAAAAC/3MP8nRiYLjIxAABE4FYlBHKYX/FKMgGZXswM+ABTFAM4TTcaxAwSwExTv0QMCvvYGAQhmKg4axAgoVB07kOrBZiFRvbfyDJym4OBAA6AQF0kQAAAA==";
    let sha = hash(&STANDARD.decode(body).unwrap());
    let url = MrmsDomain::Conus.pass2_hourly_url(END);
    let start = (END - Duration::HOUR).format(&Rfc3339).unwrap();
    let end = END.format(&Rfc3339).unwrap();
    let received = "2026-01-17T12:01:00Z";
    json!({
        "version":"noaa-mrms-v1", "requested_at":"2026-01-17T12:00:00Z",
        "completed_at":"2026-01-17T12:02:00Z",
        "sources":{ (sha.clone()): {
            "domain":"conus", "start":start, "end":end, "source_url":url,
            "received_at":received, "encoding":"grib2+gzip+base64", "body":body
        }},
        "rows":[{
            "station_id":"KORD", "domain":"conus", "start":start, "end":end,
            "liquid_in":1.0, "grid_row":0, "grid_col":0, "status":"validated",
            "source_url":url, "source_sha256":sha, "received_at":received
        }]
    })
}

fn daily_snow() -> Value {
    let url = "https://data.rcc-acis.org/MultiStnData";
    let received = "2026-01-17T12:01:00Z";
    let mut sources = json!({});
    let mut rows = vec![];
    for (date, snow) in [("2026-01-15", 1.5), ("2026-01-16", 2.5)] {
        let raw = json!({"data":[{"meta":{"sids":["KORD 5"]},"data":["1.00",snow.to_string()]}]})
            .to_string();
        let sha = hash(raw.as_bytes());
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(raw.as_bytes()).unwrap();
        sources[&sha] = json!({
            "climate_date":date, "source_url":url, "requested_stations":["KORD"],
            "received_at":received, "encoding":"gzip+base64",
            "body":STANDARD.encode(encoder.finish().unwrap())
        });
        rows.push(json!({
            "station_id":"KORD", "climate_date":date, "precip_status":"validated",
            "precip_in":1.0, "snow_status":"validated", "snow_in":snow,
            "source_url":url, "source_sha256":sha, "received_at":received
        }));
    }
    json!({
        "version":"rcc-acis-v1", "requested_at":"2026-01-17T12:00:00Z",
        "completed_at":"2026-01-17T12:02:00Z", "sources":sources, "rows":rows
    })
}

fn climate_day() -> tempfile::TempDir {
    let directory = quality_data_dir(&[]);
    let path = directory
        .path()
        .join("2026-01-17/observations_2026-01-17T12:05:00Z.parquet");
    open_connection().unwrap().execute_batch(&format!(
        "COPY (SELECT 'KORD' AS station_id, generated_at, raw_text,
                42.0::DOUBLE AS latitude, -88.0::DOUBLE AS longitude,
                temp::DOUBLE AS temperature_value, 'celsius' AS temperature_unit_code,
                'validated' AS quality_status, 'metar-consistency-v1' AS validation_version
            FROM (VALUES ('2026-01-17T05:51:00Z', 10, 'KORD 170551Z RA 10/05'),
                         ('2026-01-17T06:00:00Z', 20, 'KORD 170600Z 20/05'))
                AS reports(generated_at, temp, raw_text))
         TO '{}' (FORMAT PARQUET, KV_METADATA {{mrms_precipitation:'{}', climate_observations:'{}'}})",
        path.display(), final_hour(), daily_snow()
    )).unwrap();
    directory
}

#[tokio::test]
async fn climate_days_include_closing_intervals_but_exclude_the_closing_point() {
    let directory = climate_day();
    let weather = access(&directory);
    let cutoff = END - Duration::nanoseconds(1);
    for (days, end, snow, high) in [
        (1, cutoff, 2.5, 50.0),
        (2, cutoff, 4.0, 50.0),
        (1, END, 2.5, 68.0),
    ] {
        let req = ObservationRequest {
            start: Some(END - Duration::days(days)),
            end: Some(end),
            station_ids: "KORD".into(),
            ..day_request()
        };
        let observations = weather
            .observation_data(&req, req.station_ids())
            .await
            .unwrap();
        assert_eq!(observations.len(), 1);
        let observation = &observations[0];
        assert_eq!(observation.temp_high, high);
        assert_eq!(observation.precip_amt, Some(1.0));
        assert_eq!(observation.rain_amt, Some(1.0));
        assert_eq!(observation.mix_amt, Some(0.0));
        assert_eq!(observation.precip_phase.as_deref(), Some("rain"));
        assert_eq!(observation.snow_amt, Some(snow));
    }
}

#[test]
fn interval_end_only_restores_complete_utc_climate_days() {
    let start = END - Duration::DAY;
    let tick = Duration::nanoseconds(1);
    for (from, to) in [
        (start, END),
        (start, END - tick - tick),
        (start, END - Duration::HOUR - tick),
        (start + Duration::HOUR, END - tick),
        (start + Duration::HOUR, END + Duration::HOUR - tick),
    ] {
        assert_eq!(provisional_interval_end(from, to), to);
    }
    assert_eq!(
        provisional_interval_end(datetime!(2026-01-16 01:00 -05:00), END - tick),
        END
    );
}

#[tokio::test]
async fn staged_points_and_precipitation_match_a_direct_read_across_corrections() {
    let directory = climate_day();
    let request = ObservationRequest {
        start: Some(END - Duration::DAY),
        end: Some(END - Duration::NANOSECOND),
        station_ids: "KORD".into(),
        ..day_request()
    };
    let direct = access(&directory)
        .observation_data(&request, request.station_ids())
        .await
        .unwrap();
    assert_eq!(direct.len(), 1);
    assert_eq!(direct[0].precip_amt, Some(1.0));
    assert_eq!(direct[0].snow_amt, Some(2.5));
    let day = directory.path().join("2026-01-17");
    // Older publications omit the coordinates and precipitation metadata.
    // Only the later corrected KORD reading should determine the high.
    let connection = open_connection().unwrap();
    for i in 0..HISTORY_FILES_PER_SCAN + 1 {
        let path = day.join(format!("observations_2026-01-17T09:{i:02}:00Z.parquet"));
        connection
            .execute_batch(&format!(
                "COPY (SELECT station_id, '2026-01-17T05:51:00Z' AS generated_at,
                   35.0::DOUBLE AS temperature_value, 'celsius' AS temperature_unit_code
             FROM (VALUES ('KORD'), ('KSAW')) AS reports(station_id))
             TO '{}' (FORMAT PARQUET)",
                path.display()
            ))
            .unwrap();
    }
    let weather = access(&directory);
    let staged = weather
        .observation_data(&request, request.station_ids())
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(staged).unwrap(),
        serde_json::to_value(direct).unwrap()
    );
    assert!(
        weather.database.lock().unwrap().is_none(),
        "wide provisional reads must not populate the shared metadata cache"
    );
    let broken = day.join("observations_2026-01-17T13:00:00Z.parquet");
    std::fs::write(broken, b"truncated").unwrap();
    assert!(
        weather
            .observation_data(&request, request.station_ids())
            .await
            .is_err()
    );
}
