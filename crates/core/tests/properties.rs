//! Property-based tests for `noaa-oracle-core` SHEF precipitation parsing.

use noaa_oracle_core::shef;
use proptest::prelude::*;
use time::{Date, Duration, Month, OffsetDateTime};

fn station_strategy() -> impl Strategy<Value = String> {
    "[A-Z0-9]{3,5}"
}

fn date_strategy() -> impl Strategy<Value = Date> {
    (2020i32..=2030, 1u8..=12, 1u8..=28)
        .prop_map(|(y, m, d)| Date::from_calendar_date(y, Month::try_from(m).unwrap(), d).unwrap())
}

proptest! {
    #[test]
    fn shef_valid_bulletins_round_trip_with_exact_one_hour_intervals(
        prefix in prop_oneof![Just(".A"), Just(".AR")],
        station in station_strategy(),
        date in date_strategy(),
        hour in 0u8..=24u8,
        use_four_digit_year in any::<bool>(),
        include_z in any::<bool>(),
        issue_lag_mins in 0i64..=(48 * 60),
        hundredths in 0u32..=500u32,
    ) {
        let end = date.with_hms(hour % 24, 0, 0).unwrap().assume_utc()
            + if hour == 24 { Duration::DAY } else { Duration::ZERO };
        let issued = end + Duration::minutes(issue_lag_mins);

        let month_num: u8 = date.month().into();
        let date_str = if use_four_digit_year {
            format!("{:04}{:02}{:02}", date.year(), month_num, date.day())
        } else {
            format!("{:02}{:02}", month_num, date.day())
        };
        let tz = if include_z { " Z" } else { "" };
        let amount = f64::from(hundredths) / 100.0;
        let line = format!("{prefix} {station} {date_str}{tz} DH{hour:02}00/PPH {amount:.2}");

        let parsed = shef::parse(&line, issued).expect("valid SHEF line must parse");
        prop_assert_eq!(parsed.len(), 1);
        let row = &parsed[0];
        prop_assert_eq!(&row.source_station_id, &station);
        prop_assert_eq!(row.end, end);
        prop_assert_eq!(row.end - row.start, Duration::hours(1));
        prop_assert_eq!(row.status.as_str(), "validated");
        prop_assert!(row.reason.is_none());
        let liq = row.liquid_in.expect("validated report has amount");
        prop_assert!((liq - amount).abs() < 1e-9);
    }

    #[test]
    fn shef_out_of_range_amounts_are_marked_rejected(
        station in station_strategy(),
        date in date_strategy(),
        hour in 0u8..=23u8,
        extra_hundredths in 501u32..=5000u32,
        negative in any::<bool>(),
    ) {
        let end = date.with_hms(hour, 0, 0).unwrap().assume_utc();
        let issued = end + Duration::minutes(15);
        let month_num: u8 = date.month().into();
        let amount = if negative {
            -(f64::from(extra_hundredths) / 100.0)
        } else {
            f64::from(extra_hundredths) / 100.0
        };
        let line = format!(
            ".A {station} {:04}{:02}{:02} Z DH{hour:02}00/PPH {amount:.2}",
            date.year(),
            month_num,
            date.day()
        );
        let parsed = shef::parse(&line, issued).expect("out-of-range amount still parses as rejected");
        prop_assert_eq!(parsed.len(), 1);
        prop_assert_eq!(parsed[0].status.as_str(), "rejected");
        prop_assert!(parsed[0].reason.is_some());
    }

    #[test]
    fn shef_missing_and_trace_markers_have_no_liquid_value(
        station in station_strategy(),
        date in date_strategy(),
        hour in 0u8..=23u8,
        code in prop_oneof![Just("M"), Just("T")],
    ) {
        let end = date.with_hms(hour, 0, 0).unwrap().assume_utc();
        let issued = end + Duration::minutes(5);
        let month_num: u8 = date.month().into();
        let line = format!(
            ".A {station} {:04}{:02}{:02} Z DH{hour:02}00/PPH {code}",
            date.year(),
            month_num,
            date.day()
        );
        let parsed = shef::parse(&line, issued).expect("M/T markers must parse");
        prop_assert_eq!(parsed.len(), 1);
        prop_assert_eq!(parsed[0].status.as_str(), "missing");
        prop_assert_eq!(parsed[0].liquid_in, None);
    }

    #[test]
    fn shef_rejects_future_or_stale_observations(
        station in station_strategy(),
        date in date_strategy(),
        hour in 0u8..=23u8,
        offset_mins in prop_oneof![-10_000i64..=-1i64, (48 * 60 + 1)..=10_000i64],
    ) {
        let end = date.with_hms(hour, 0, 0).unwrap().assume_utc();
        let issued = end + Duration::minutes(offset_mins);
        let month_num: u8 = date.month().into();
        let line = format!(
            ".A {station} {:04}{:02}{:02} Z DH{hour:02}00/PPH 0.10",
            date.year(),
            month_num,
            date.day()
        );
        prop_assert!(shef::parse(&line, issued).is_err());
    }

    #[test]
    fn shef_rejects_non_utc_timezones(
        station in station_strategy(),
        tz in prop_oneof![Just("C"), Just("E"), Just("P"), Just("M"), Just("CD"), Just("ES")],
    ) {
        let issued = OffsetDateTime::from_unix_timestamp(1_760_000_000).unwrap();
        let end = issued - Duration::hours(1);
        let month_num: u8 = end.month().into();
        let line = format!(
            ".A {station} {:04}{:02}{:02} {tz} DH{:02}00/PPH 0.10",
            end.year(),
            month_num,
            end.day(),
            end.hour()
        );
        prop_assert!(shef::parse(&line, issued).is_err());
    }
}
