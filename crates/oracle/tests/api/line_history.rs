//! `GET /oracle/lines/history`: the past windows lines are fitted on.

use crate::helpers::{MockWeatherAccess, TestApp, spawn_app};
use axum::http::StatusCode;
use oracle::lines::{LinePair, utc_midnight};
use std::sync::Arc;
use time::{Duration, OffsetDateTime};

#[tokio::test]
async fn line_history_lists_the_last_30_days_of_the_targets_asked_for() {
    let test_app = spawn_app(Arc::new(MockWeatherAccess::new())).await;
    let today = utc_midnight(test_app.clock.now());
    let day = |ago: i64| today - Duration::days(ago);
    for ago in [31, 30, 2, 1] {
        store(
            &test_app,
            day(ago),
            vec![
                pair("KORD", "temp_high", day(ago)),
                pair("KORD", "wind_speed", day(ago)),
                pair("KSAW", "temp_high", day(ago)),
                pair("KDEN", "temp_high", day(ago)),
            ],
        )
        .await;
    }

    let pairs: Vec<LinePair> = test_app
        .get_json("/oracle/lines/history?targets=KSAW,KORD&metrics=temp_high")
        .await;
    let expected: Vec<LinePair> = ["KORD", "KSAW"]
        .iter()
        .flat_map(|target| [30, 2, 1].map(|ago| pair(target, "temp_high", day(ago))))
        .collect();
    assert_eq!(pairs, expected);

    let every_metric: Vec<LinePair> = test_app
        .get_json("/oracle/lines/history?targets=KORD")
        .await;
    assert_eq!(every_metric.len(), 6);
    let none: Vec<LinePair> = test_app
        .get_json("/oracle/lines/history?targets=KBOS")
        .await;
    assert!(none.is_empty());
}

#[tokio::test]
async fn line_history_refuses_what_lines_refuses() {
    let test_app = spawn_app(Arc::new(MockWeatherAccess::new())).await;
    for query in [
        "targets=",
        "targets=KORD&metrics=wind_direction",
        "targets=KORD&source=nope",
        "targets=KORD&window_hours=0",
    ] {
        let (status, body) = test_app
            .get(&format!("/oracle/lines/history?{query}"))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
        assert_eq!(
            test_app.get(&format!("/oracle/lines?{query}")).await,
            (status, body),
            "{query}"
        );
    }
}

fn pair(target: &str, metric: &str, window_start: OffsetDateTime) -> LinePair {
    LinePair {
        target: target.into(),
        metric: metric.into(),
        window_start,
        baseline: 41.0,
        observed: 43.5,
    }
}

async fn store(test_app: &TestApp, start: OffsetDateTime, pairs: Vec<LinePair>) {
    test_app
        .state
        .database
        .store_line_window("noaa_weather", 24, start, pairs, test_app.clock.now())
        .await
        .unwrap();
}
