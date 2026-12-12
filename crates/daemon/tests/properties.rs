//! Property-based tests for `daemon` backfill window partitioning and station splitting.

use std::collections::{BTreeMap, HashMap};

use daemon::{CityWeather, WeatherStation, backfill, split_cityweather};
use proptest::prelude::*;
use time::{Duration, OffsetDateTime};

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
}
