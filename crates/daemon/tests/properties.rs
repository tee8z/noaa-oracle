//! Property-based tests for `daemon` backfill window partitioning and station splitting.

use std::collections::{BTreeMap, HashMap};

use daemon::{
    CityWeather, CreationDate, CurrentWeather, Data, DataReading, Dwml, Forecast, Head, Location,
    Metar, Name, Observation, Parameter, Point, Product, Time, TimeLayout, Type, Units,
    WeatherForecast, WeatherStation, backfill, split_cityweather,
};
use proptest::prelude::*;
use time::{Duration, OffsetDateTime, format_description::well_known::Rfc3339};

fn station(id: &str) -> WeatherStation {
    WeatherStation {
        station_id: id.to_string(),
        station_name: format!("Station {id}"),
        state: "CO".to_string(),
        iata_id: id.to_string(),
        elevation_m: Some(1600.0),
        latitude: "39.8561".to_string(),
        longitude: "-104.6737".to_string(),
        reports_metar: true,
    }
}

proptest! {
    #[test]
    fn backfill_windows_partition_requested_hours_without_gaps_or_overlaps(
        end_ts in 1_600_000_000i64..=1_900_000_000i64,
        nanos in 0u32..1_000_000_000u32,
        hours in 1u32..=96u32,
    ) {
        let raw_end = OffsetDateTime::from_unix_timestamp(end_ts)
            .unwrap()
            .replace_nanosecond(nanos)
            .unwrap();
        let plan = backfill::windows(raw_end, hours).expect("valid 1..=96 hours must succeed");
        prop_assert!(!plan.is_empty());
        prop_assert!(plan.len() <= 16);

        let total_hours: u32 = plan.iter().map(|w| w.hours).sum();
        prop_assert_eq!(total_hours, hours);
        prop_assert_eq!(plan[0].end, raw_end.replace_nanosecond(0).unwrap());

        for w in &plan {
            prop_assert!((1..=6).contains(&w.hours));
            prop_assert_eq!(w.end.nanosecond(), 0);
        }

        // Windows are ordered newest-first and strictly contiguous.
        for pair in plan.windows(2) {
            prop_assert_eq!(
                pair[0].end - Duration::hours(i64::from(pair[0].hours)),
                pair[1].end
            );
        }

        // Oldest start equals truncated end - total hours.
        let last = plan.last().unwrap();
        let oldest_start = last.end - Duration::hours(i64::from(last.hours));
        prop_assert_eq!(
            oldest_start,
            raw_end.replace_nanosecond(0).unwrap() - Duration::hours(i64::from(hours))
        );
    }

    #[test]
    fn backfill_windows_rejects_out_of_range_hours(
        hours in prop_oneof![Just(0u32), 97u32..=10_000u32],
    ) {
        let end = OffsetDateTime::from_unix_timestamp(1_760_000_000).unwrap();
        prop_assert!(backfill::windows(end, hours).is_err());
    }

    #[test]
    fn split_cityweather_is_exact_partition_respecting_chunk_cap(
        keys in prop::collection::btree_set("[A-Z]{4}", 0..40),
        max_keys in 1usize..=20usize,
    ) {
        let city_data: HashMap<String, WeatherStation> = keys
            .iter()
            .map(|k| (k.clone(), station(k)))
            .collect();
        let original = CityWeather { city_data };

        let chunks = split_cityweather(original, max_keys);

        if keys.is_empty() {
            prop_assert!(chunks.is_empty());
        } else {
            let expected_chunks = keys.len().div_ceil(max_keys);
            prop_assert_eq!(chunks.len(), expected_chunks);
        }

        let mut seen = BTreeMap::new();
        for chunk in &chunks {
            prop_assert!(!chunk.city_data.is_empty());
            prop_assert!(chunk.city_data.len() <= max_keys);
            for (k, v) in &chunk.city_data {
                prop_assert_eq!(&v.station_id, k);
                prop_assert!(seen.insert(k.clone(), ()).is_none(), "duplicate station across chunks");
            }
        }
        prop_assert_eq!(seen.len(), keys.len());
        for k in &keys {
            prop_assert!(seen.contains_key(k));
        }
    }

    #[test]
    fn metar_to_current_weather_and_observation_invariants(
        station in "K[A-J]{3}",
        ts in 1_704_067_200i64..=1_861_920_000i64,
        lat_hundredths in -9000i32..=9000i32,
        lon_hundredths in -18000i32..=18000i32,
        temp_c in -40i32..=45i32,
        dew_drop in 0i32..=15i32,
        wind_dir_tens in 1i64..=36i64,
        wind_speed_kt in 1i64..=80i64,
    ) {
        let obs_time = OffsetDateTime::from_unix_timestamp(ts).unwrap();
        let dew_c = (temp_c - dew_drop).max(-45);
        let fmt_c = |t: i32| {
            if t < 0 {
                format!("M{:02}", -t)
            } else {
                format!("{t:02}")
            }
        };
        let wind_dir = wind_dir_tens * 10;
        let raw_text = format!(
            "METAR {station} {:02}{:02}{:02}Z {wind_dir:03}{wind_speed_kt:02}KT 10SM {}/{} RMK AO2",
            obs_time.day(),
            obs_time.hour(),
            obs_time.minute(),
            fmt_c(temp_c),
            fmt_c(dew_c),
        );
        let lat = f64::from(lat_hundredths) / 100.0;
        let lon = f64::from(lon_hundredths) / 100.0;

        let metar = Metar {
            raw_text: raw_text.clone(),
            metar_type: Some("METAR".into()),
            station_id: station.clone(),
            observation_time: Some(obs_time.format(&Rfc3339).unwrap()),
            latitude: Some(format!("{lat:.2}")),
            longitude: Some(format!("{lon:.2}")),
            temp_c: Some(temp_c.to_string()),
            dewpoint_c: Some(dew_c.to_string()),
            wind_dir_degrees: Some(wind_dir.to_string()),
            wind_speed_kt: Some(wind_speed_kt.to_string()),
            elevation_m: Some("100.0".into()),
            wx_string: None,
            precip_in: None,
        };

        let cw = CurrentWeather::try_from(metar.clone()).expect("consistent METAR must convert");
        prop_assert_eq!(cw.quality_status.as_str(), "validated");
        prop_assert!(cw.quality_reason.is_none());
        prop_assert!(cw.quality_metrics.is_none());
        prop_assert_eq!(cw.temperature_value, Some(f64::from(temp_c)));
        prop_assert_eq!(cw.dewpoint_value, Some(f64::from(dew_c)));
        prop_assert_eq!(cw.wind_speed, Some(wind_speed_kt));
        prop_assert_eq!(cw.wind_direction, Some(wind_dir));
        prop_assert_eq!(cw.precip_in, Some(0.0));

        let obs = Observation::try_from(cw).expect("CurrentWeather must convert to Observation");
        prop_assert_eq!(&obs.station_id, &station);
        prop_assert!((obs.latitude - lat).abs() < 1e-6);
        prop_assert!((obs.longitude - lon).abs() < 1e-6);
        prop_assert_eq!(obs.temperature_value, Some(f64::from(temp_c)));
        prop_assert_eq!(obs.dewpoint_value, Some(f64::from(dew_c)));
        prop_assert_eq!(obs.wind_speed, Some(wind_speed_kt));
        prop_assert_eq!(obs.wind_direction, Some(wind_dir));
        prop_assert_eq!(obs.quality_status.as_deref(), Some("validated"));
        prop_assert_eq!(obs.validation_version.as_deref(), Some("metar-consistency-v1"));
        let reparsed = OffsetDateTime::parse(&obs.generated_at, &Rfc3339).unwrap();
        prop_assert_eq!(reparsed, obs_time);

        // Contradicting decoded temperature by >= 2 C must be flagged rejected.
        let mut contradicted = metar.clone();
        contradicted.temp_c = Some((temp_c + 3).to_string());
        let bad_cw = CurrentWeather::try_from(contradicted).unwrap();
        prop_assert_eq!(bad_cw.quality_status.as_str(), "rejected");
        prop_assert!(bad_cw.quality_reason.is_some());
        prop_assert!(bad_cw.quality_metrics.is_some());

        // Rain gauge outage (PNO) flags precipitation without failing conversion.
        let mut pno = metar.clone();
        pno.raw_text = format!("{raw_text} PNO");
        let pno_cw = CurrentWeather::try_from(pno).unwrap();
        prop_assert_eq!(pno_cw.quality_status.as_str(), "rejected");
        prop_assert!(
            pno_cw
                .quality_metrics
                .as_deref()
                .is_some_and(|m| m.contains("precipitation"))
        );

        // Out-of-range coordinates must error cleanly.
        let mut bad_lat = metar;
        bad_lat.latitude = Some("91.0".into());
        prop_assert!(CurrentWeather::try_from(bad_lat).is_err());
    }

    #[test]
    fn dwml_forecast_parsing_and_conversion_invariants(
        station in "K[A-Z]{3}",
        base_hour in 1_750_000_000i64..=1_800_000_000i64,
        temps in prop::collection::vec(-50i64..=120i64, 1..=5),
        wind_knots in 0i64..=150i64,
    ) {
        let aligned = base_hour - (base_hour % 3600);
        let created = OffsetDateTime::from_unix_timestamp(aligned - 3600).unwrap();
        let fmt_offset = |dt: OffsetDateTime| -> String {
            let s = dt.format(&Rfc3339).unwrap();
            s.replace('Z', "+00:00")
        };

        let mut period_times = vec![Time::LayoutKey("k-p12h".into())];
        for i in 0..temps.len() {
            let start = OffsetDateTime::from_unix_timestamp(aligned + (i as i64) * 12 * 3600).unwrap();
            let end = start + Duration::hours(12);
            period_times.push(Time::StartTime(fmt_offset(start)));
            period_times.push(Time::EndTime(fmt_offset(end)));
        }
        let instant_at = OffsetDateTime::from_unix_timestamp(aligned + 3600).unwrap();
        let instant_times = vec![
            Time::LayoutKey("k-p1h".into()),
            Time::StartTime(fmt_offset(instant_at)),
        ];

        let dwml = Dwml {
            head: Some(Head {
                product: Some(Product {
                    creation_date: Some(CreationDate {
                        refresh_frequency: Some("PT30M".into()),
                        value: created.format(&Rfc3339).unwrap(),
                    }),
                }),
            }),
            data: Data {
                location: vec![Location {
                    location_key: "point1".into(),
                    point: Point {
                        latitude: "39.86".into(),
                        longitude: "-104.67".into(),
                    },
                    station_id: Some(station.clone()),
                }],
                time_layout: vec![
                    TimeLayout {
                        time_coordinate: "local".into(),
                        summarization: Some("none".into()),
                        time: period_times,
                    },
                    TimeLayout {
                        time_coordinate: "local".into(),
                        summarization: Some("none".into()),
                        time: instant_times,
                    },
                ],
                parameters: vec![Parameter {
                    applicable_location: "point1".into(),
                    temperature: Some(vec![DataReading {
                        name: Name::DailyMaximumTemperature,
                        value: temps.iter().map(ToString::to_string).collect(),
                        reading_type: Type::Maximum,
                        units: Units::Fahrenheit,
                        time_layout: "k-p12h".into(),
                    }]),
                    wind_speed: Some(DataReading {
                        name: Name::WindSpeed,
                        value: vec![wind_knots.to_string()],
                        reading_type: Type::Sustained,
                        units: Units::Knots,
                        time_layout: "k-p1h".into(),
                    }),
                    ..Default::default()
                }],
            },
        };

        let grouped = HashMap::<String, Vec<WeatherForecast>>::try_from(dwml.clone())
            .expect("valid DWML must convert");
        let rows = grouped.get(&station).expect("station rows present");
        prop_assert_eq!(rows.len(), temps.len() + 1);

        for pair in rows.windows(2) {
            prop_assert!((pair[0].begin_time, pair[0].end_time) < (pair[1].begin_time, pair[1].end_time));
        }

        let mut period_count = 0usize;
        let mut instant_count = 0usize;
        for wf in rows.iter().cloned() {
            let is_instant = wf.begin_time == wf.end_time;
            let fc = Forecast::try_from(wf).expect("valid WeatherForecast must convert to Forecast");
            prop_assert_eq!(fc.forecast_interval_version.as_deref(), Some("ndfd-native-v1"));
            prop_assert_eq!(fc.quality_status.as_deref(), Some("validated"));
            prop_assert!(fc.quality_reason.is_none());
            prop_assert!(
                fc.source_layouts
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
                    .is_some()
            );
            if is_instant {
                prop_assert_eq!(fc.interval_kind.as_deref(), Some("instant"));
                prop_assert_eq!(fc.wind_speed, Some(wind_knots));
                instant_count += 1;
            } else {
                prop_assert_eq!(fc.interval_kind.as_deref(), Some("period"));
                period_count += 1;
            }
        }
        prop_assert_eq!(period_count, temps.len());
        prop_assert_eq!(instant_count, 1);

        // Mismatched value count vs layout intervals must error cleanly.
        let mut bad_len = dwml.clone();
        bad_len.data.parameters[0].temperature.as_mut().unwrap()[0]
            .value
            .push("70".into());
        prop_assert!(HashMap::<String, Vec<WeatherForecast>>::try_from(bad_len).is_err());

        // Out-of-range temperature preserves the row as rejected with None value.
        let mut out_of_range = dwml;
        out_of_range.data.parameters[0].temperature.as_mut().unwrap()[0].value[0] = "999".into();
        let grouped = HashMap::<String, Vec<WeatherForecast>>::try_from(out_of_range).unwrap();
        let first_period = grouped[&station]
            .iter()
            .find(|row| row.begin_time < row.end_time)
            .cloned()
            .unwrap();
        let rejected = Forecast::try_from(first_period).unwrap();
        prop_assert_eq!(rejected.quality_status.as_deref(), Some("rejected"));
        prop_assert!(rejected.quality_reason.is_some());
        prop_assert_eq!(rejected.max_temp, None);
    }
}
