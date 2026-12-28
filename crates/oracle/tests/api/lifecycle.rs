//! An event from creation to attestation, driven by the injected clock and
//! mocked NOAA data. The attestation must unlock exactly the locking point
//! of the winning outcome, and never change once published.

use crate::helpers::{MockWeatherAccess, TestApp, event_at, fitted_line, metric, spawn_app};
use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use dlctix::{attestation_locking_point, secp::MaybePoint};
use oracle::{
    Event, EventStatus, Forecast, ForecastRequest, Observation, scoring::outcome_message,
};
use serde_json::{Value, json};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicI64, AtomicU8, AtomicUsize, Ordering},
};
use time::{Duration, Time, UtcOffset, format_description::well_known::Rfc3339};
use uuid::{NoContext, Timestamp, Uuid};

/// Explicitly configure both provisional and audited fixture paths. Production
/// readers must never implement the strict methods by delegating this way.
fn set_forecasts<F>(weather: &mut MockWeatherAccess, result: F)
where
    F: Fn(&ForecastRequest, Vec<String>) -> Result<Vec<Forecast>, oracle::weather_data::Error>
        + Clone
        + Send
        + 'static,
{
    weather.expect_forecasts_data().returning(result.clone());
    let assessed = result.clone();
    weather
        .expect_forecast_assessment()
        .returning(move |request, stations| assessed(request, stations).map(forecast_assessments));
    weather
        .expect_settlement_forecasts()
        .returning(move |request, stations| {
            result(request, stations).map(settlement_forecast_values)
        });
}

/// The whole-period baselines provisional readings use, from the same daily
/// fixture forecasts as settlement.
fn forecast_assessments(rows: Vec<Forecast>) -> Vec<oracle::weather_data::ForecastAssessment> {
    settlement_forecast_values(rows)
        .into_iter()
        .map(|value| oracle::weather_data::ForecastAssessment {
            reason: value.value.is_none().then(|| "no forecast".into()),
            station_id: value.station_id,
            metric: value.metric,
            value: value.value,
            native_intervals: vec![],
        })
        .collect()
}

/// Convert daily fixture forecasts into the strict whole-window value shape.
fn settlement_forecast_values(rows: Vec<Forecast>) -> Vec<oracle::weather_data::SettlementValue> {
    use std::collections::BTreeMap;
    let mut values: BTreeMap<(String, &str), Option<f64>> = BTreeMap::new();
    for row in rows {
        for (metric, value) in [
            ("temp_high", Some(row.temp_high as f64)),
            ("temp_low", Some(row.temp_low as f64)),
            ("wind_speed", row.wind_speed.map(|value| value as f64)),
            (
                "wind_direction",
                row.wind_direction.map(|value| value as f64),
            ),
            ("rain_amt", row.rain_amt),
            ("snow_amt", row.snow_amt),
            ("precip_amt", row.precip_amt),
            ("humidity", row.humidity_max.map(|value| value as f64)),
        ] {
            values
                .entry((row.station_id.clone(), metric))
                .and_modify(|existing| {
                    *existing = existing.zip(value).map(|(a, b)| match metric {
                        "rain_amt" | "snow_amt" | "precip_amt" => a + b,
                        "temp_low" => a.min(b),
                        _ => a.max(b),
                    });
                })
                .or_insert(value);
        }
    }
    values
        .into_iter()
        .map(
            |((station_id, metric), value)| oracle::weather_data::SettlementValue {
                station_id,
                metric: metric.into(),
                value,
            },
        )
        .collect()
}

fn set_observations<F>(weather: &mut MockWeatherAccess, result: F)
where
    F: Fn(
            &oracle::ObservationRequest,
            Vec<String>,
        ) -> Result<Vec<Observation>, oracle::weather_data::Error>
        + Clone
        + Send
        + 'static,
{
    weather.expect_observation_data().returning(result.clone());
    weather.expect_settlement_observations().returning(
        move |request, stations, cutoff, metrics| {
            // All lifecycle fixtures configure a two-hour signing grace.
            assert_eq!(cutoff, request.end.unwrap() + Duration::hours(2));
            assert!(!metrics.is_empty(), "settlement passes the event's metrics");
            result(request, stations).map(|rows| rows.into_iter().map(Into::into).collect())
        },
    );
}

fn forecast(station: &str, temp_high: i64, temp_low: i64, wind_speed: i64) -> Forecast {
    Forecast {
        station_id: station.into(),
        date: "2030-01-01".into(),
        start_time: String::new(),
        end_time: String::new(),
        temp_low,
        temp_high,
        wind_speed: Some(wind_speed),
        wind_direction: None,
        humidity_max: None,
        humidity_min: None,
        temp_unit_code: "fahrenheit".into(),
        precip_chance: None,
        rain_amt: None,
        snow_amt: None,
        ice_amt: None,
        precip_amt: None,
        mix_amt: None,
        precip_phase: None,
    }
}

fn observation(station: &str, temp_high: f64, temp_low: f64, wind_speed: i64) -> Observation {
    Observation {
        station_id: station.into(),
        start_time: "2030-01-01T00:00:00Z".into(),
        end_time: "2030-01-02T00:00:00Z".into(),
        latest_temp: None,
        latest_temp_time: None,
        temp_low,
        temp_high,
        wind_speed: Some(wind_speed),
        temp_unit_code: "fahrenheit".into(),
        wind_direction: None,
        humidity: None,
        rain_amt: None,
        snow_amt: None,
        ice_amt: None,
        precip_amt: None,
        mix_amt: None,
        precip_phase: None,
    }
}

fn forecasts_in_window(
    request: &ForecastRequest,
    stations: &[(&str, i64, i64, i64)],
) -> Vec<Forecast> {
    let start = request.start.unwrap().to_offset(UtcOffset::UTC);
    let end = request.end.unwrap().to_offset(UtcOffset::UTC);
    let last_day = (end - Duration::nanoseconds(1)).date();
    std::iter::successors(Some(start.date()), |date| date.next_day())
        .take_while(|date| *date <= last_day)
        .flat_map(|date| {
            stations.iter().map(move |&(station, high, low, wind)| {
                let mut forecast = forecast(station, high, low, wind);
                forecast.date = date.to_string();
                forecast.start_time = date
                    .with_time(Time::MIDNIGHT)
                    .assume_utc()
                    .max(start)
                    .format(&Rfc3339)
                    .unwrap();
                forecast.end_time = (date.with_time(Time::MIDNIGHT).assume_utc()
                    + Duration::days(1))
                .min(end)
                .format(&Rfc3339)
                .unwrap();
                forecast
            })
        })
        .collect()
}

/// KORD: forecast 70/50/10, observed 75/50/10. KSAW: forecast 40/30/5,
/// observed 40/29/8.
async fn app_with_weather() -> TestApp {
    let mut weather = MockWeatherAccess::new();
    set_forecasts(&mut weather, |request, _| {
        Ok(forecasts_in_window(
            request,
            &[("KORD", 70, 50, 10), ("KSAW", 40, 30, 5)],
        ))
    });
    set_observations(&mut weather, |_, _| {
        Ok(vec![
            observation("KORD", 75.0, 50.0, 10),
            observation("KSAW", 40.0, 29.4, 8),
        ])
    });
    spawn_app(Arc::new(weather)).await
}

fn pick(target: &str, metric: &str, prediction: &str) -> Value {
    json!({"target": target, "metric": metric, "prediction": prediction})
}

/// Creates an event and submits entries with the given picks, in id order.
async fn event_with_entries(test_app: &TestApp, picks: Vec<Vec<Value>>) -> (Event, Vec<Uuid>) {
    let ids = picks.iter().map(|_| Uuid::now_v7()).collect();
    event_with_entry_ids(test_app, picks, ids).await
}

async fn event_with_entry_ids(
    test_app: &TestApp,
    picks: Vec<Vec<Value>>,
    ids: Vec<Uuid>,
) -> (Event, Vec<Uuid>) {
    let (status, body) = test_app.create_event(&event_at(test_app.clock.now())).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let event: Event = serde_json::from_slice(&body).unwrap();
    let entries: Vec<Value> = ids
        .iter()
        .zip(picks)
        .map(|(id, picks)| json!({"id": id, "event_id": event.id, "picks": picks}))
        .collect();
    let (status, body) = test_app
        .submit_entries(event.id, json!({"event_id": event.id, "entries": entries}))
        .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    (event, ids)
}

async fn fetch(test_app: &TestApp, id: Uuid) -> Event {
    test_app.get_json(&format!("/oracle/events/{id}")).await
}

fn assert_attests(test_app: &TestApp, event: &Event, winners: &[usize]) {
    let attestation = event.attestation.expect("attested");
    let locking_point = attestation_locking_point(
        test_app.oracle.public_key(),
        event.nonce_point,
        outcome_message(winners),
    );
    assert!(matches!(locking_point, MaybePoint::Valid(_)));
    assert_eq!(attestation.base_point_mul(), locking_point);
    assert!(
        event
            .event_announcement
            .locking_points
            .contains(&locking_point)
    );
}

#[tokio::test]
async fn source_work_crossing_expiry_does_not_publish_an_attestation() {
    let clock = Arc::new(Mutex::new(None::<crate::helpers::TestClock>));
    let source_clock = clock.clone();
    let mut weather = MockWeatherAccess::new();
    set_forecasts(&mut weather, |request, _| {
        Ok(forecasts_in_window(
            request,
            &[("KORD", 70, 50, 10), ("KSAW", 40, 30, 5)],
        ))
    });
    set_observations(&mut weather, move |request, _| {
        source_clock
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .set(request.end.unwrap() + Duration::hours(26));
        Ok(vec![
            observation("KORD", 75.0, 50.0, 10),
            observation("KSAW", 40.0, 29.4, 8),
        ])
    });
    let app = spawn_app(Arc::new(weather)).await;
    *clock.lock().unwrap() = Some(app.clock.clone());
    let (event, _) = event_with_entries(
        &app,
        vec![
            vec![
                pick("KORD", "temp_high", "Over"),
                pick("KORD", "temp_low", "Par"),
            ];
            3
        ],
    )
    .await;
    app.clock.set(event.signing_date);
    let summary = app.oracle.etl_data(1).await.unwrap();
    assert_eq!(summary.expired, 1);
    assert_eq!(summary.attested, 0);
    let stored = fetch(&app, event.id).await;
    assert!(stored.attestation.is_none());
    assert!(stored.entries.iter().all(|entry| entry.score.is_none()));
}

#[tokio::test]
async fn the_best_entry_is_attested_after_the_signing_date() {
    let test_app = app_with_weather().await;
    let (event, ids) = event_with_entries(
        &test_app,
        vec![
            // 10 (over) + 20 (par) = 30
            vec![
                pick("KORD", "temp_high", "Over"),
                pick("KORD", "temp_low", "Par"),
            ],
            // 0 + 10 (29.4 rounds under 30) = 10
            vec![
                pick("KORD", "temp_high", "Under"),
                pick("KSAW", "temp_low", "Under"),
            ],
            // 20 + 20 = 40: the winner
            vec![
                pick("KSAW", "temp_high", "Par"),
                pick("KORD", "wind_speed", "Par"),
            ],
        ],
    )
    .await;

    // Before the window nothing is read or scored.
    test_app.run_etl().await;
    let live = fetch(&test_app, event.id).await;
    assert_eq!(live.status, EventStatus::Live);
    assert!(live.entries.iter().all(|entry| entry.score.is_none()));
    assert!(live.readings.is_empty());
    assert!(live.weather.is_empty());

    // Inside the window entries are scored but nothing is signed.
    test_app
        .clock
        .set(event.start_observation_date + Duration::hours(1));
    test_app.run_etl().await;
    let running = fetch(&test_app, event.id).await;
    assert_eq!(running.status, EventStatus::Running);
    let base_scores: Vec<Option<i64>> = running.entries.iter().map(|e| e.base_score).collect();
    assert_eq!(base_scores, vec![Some(30), Some(10), Some(40)]);
    assert!(running.attestation.is_none());

    // Completed but before the signing date: still unsigned.
    test_app.clock.set(event.end_observation_date);
    test_app.run_etl().await;
    assert!(fetch(&test_app, event.id).await.attestation.is_none());

    test_app.clock.set(event.signing_date);
    test_app.run_etl().await;
    let signed = fetch(&test_app, event.id).await;
    assert_eq!(signed.status, EventStatus::Signed);
    assert_eq!(signed.entry_ids, ids);
    assert_attests(&test_app, &signed, &[2]);

    // Later passes never change a published attestation.
    test_app.clock.set(event.signing_date + Duration::hours(1));
    test_app.run_etl().await;
    assert_eq!(
        fetch(&test_app, event.id).await.attestation,
        signed.attestation
    );
}

/// An event the published observations cannot cover is counted apart from
/// one held for another reason, which alone ages the attestable gauge.
#[tokio::test]
async fn metrics_count_events_blocked_on_source_coverage_apart() {
    let blocked_start = Arc::new(AtomicI64::new(0));
    let mut weather = MockWeatherAccess::new();
    set_forecasts(&mut weather, |request, _| {
        Ok(forecasts_in_window(
            request,
            &[("KORD", 70, 50, 10), ("KSAW", 40, 30, 5)],
        ))
    });
    let start = blocked_start.clone();
    set_observations(&mut weather, move |request, _| {
        if request.start.unwrap().unix_timestamp() == start.load(Ordering::SeqCst) {
            Err(oracle::weather_data::Error::ObservationCoverage {
                stations: vec!["KSAW".into()],
                reason: "usable reports have a gap longer than 90 minutes".into(),
            })
        } else {
            Err(oracle::weather_data::Error::QualityUnavailable)
        }
    });
    let test_app = spawn_app(Arc::new(weather)).await;
    let picks = || {
        vec![
            vec![pick("KORD", "temp_high", "Over")],
            vec![pick("KORD", "temp_high", "Under")],
            vec![pick("KSAW", "temp_high", "Par")],
        ]
    };
    let (blocked, _) = event_with_entries(&test_app, picks()).await;
    blocked_start.store(
        blocked.start_observation_date.unix_timestamp(),
        Ordering::SeqCst,
    );
    test_app
        .clock
        .set(test_app.clock.now() + Duration::hours(1));
    let (attestable, _) = event_with_entries(&test_app, picks()).await;

    test_app
        .clock
        .set(attestable.signing_date + Duration::seconds(60));
    test_app.run_etl().await;
    for event in [&blocked, &attestable] {
        let event = fetch(&test_app, event.id).await;
        assert!(event.attestation.is_none());
        assert_eq!(event.settlement_block.unwrap().code, "source_unavailable");
    }
    let text = test_app.metrics().await;
    assert_eq!(metric(&text, "oracle_events_awaiting_attestation"), 2);
    assert_eq!(metric(&text, "oracle_events_blocked_on_source_coverage"), 1);
    assert_eq!(
        metric(
            &text,
            "oracle_oldest_event_awaiting_attestation_age_seconds"
        ),
        3660
    );
    assert_eq!(
        metric(&text, "oracle_oldest_attestable_event_age_seconds"),
        60
    );
}

/// A pass told to stop leaves its events for the next one, so a shutting-down process can
/// release the processing lease at once.
#[tokio::test]
async fn a_stopped_pass_leaves_its_events_for_the_next() {
    let test_app = app_with_weather().await;
    let (event, _) = event_with_entries(
        &test_app,
        vec![
            vec![pick("KORD", "temp_high", "Over")],
            vec![pick("KORD", "temp_high", "Under")],
            vec![pick("KORD", "temp_high", "Par")],
        ],
    )
    .await;
    test_app.clock.set(event.signing_date);
    let stop = tokio_util::sync::CancellationToken::new();
    stop.cancel();
    let summary = test_app.oracle.etl_data_until(1, &stop).await.unwrap();
    assert_eq!((summary.attested, summary.failed), (0, 0));
    assert!(fetch(&test_app, event.id).await.attestation.is_none());
    test_app.run_etl().await;
    assert!(fetch(&test_app, event.id).await.attestation.is_some());
}

#[tokio::test]
async fn metrics_follow_an_event_to_its_attestation() {
    let test_app = app_with_weather().await;
    let (event, _) = event_with_entries(
        &test_app,
        vec![
            vec![pick("KORD", "temp_high", "Over")],
            vec![pick("KORD", "temp_high", "Under")],
            vec![pick("KSAW", "temp_high", "Par")],
        ],
    )
    .await;
    let text = test_app.metrics().await;
    assert_eq!(metric(&text, r#"oracle_events{state="live"}"#), 1);
    assert_eq!(metric(&text, r#"oracle_events{state="completed"}"#), 0);
    assert_eq!(metric(&text, "oracle_events_awaiting_attestation"), 0);
    assert_eq!(metric(&text, "oracle_etl_lease_held"), 0);

    // The window ended; the signing date is still ahead.
    test_app.clock.set(event.end_observation_date);
    let text = test_app.metrics().await;
    assert_eq!(metric(&text, r#"oracle_events{state="live"}"#), 0);
    assert_eq!(metric(&text, r#"oracle_events{state="completed"}"#), 1);
    assert_eq!(metric(&text, "oracle_events_awaiting_attestation"), 1);
    assert_eq!(
        metric(
            &text,
            "oracle_oldest_event_awaiting_attestation_age_seconds"
        ),
        0
    );

    // Overdue by a minute: the age shows how long.
    test_app
        .clock
        .set(event.signing_date + Duration::seconds(60));
    let text = test_app.metrics().await;
    assert_eq!(
        metric(
            &text,
            "oracle_oldest_event_awaiting_attestation_age_seconds"
        ),
        60
    );

    test_app.run_etl().await;
    let text = test_app.metrics().await;
    assert_eq!(metric(&text, r#"oracle_events{state="completed"}"#), 0);
    assert_eq!(metric(&text, r#"oracle_events{state="signed"}"#), 1);
    assert_eq!(metric(&text, "oracle_events_awaiting_attestation"), 0);
    assert_eq!(
        metric(
            &text,
            "oracle_oldest_event_awaiting_attestation_age_seconds"
        ),
        0
    );
    assert_eq!(metric(&text, "oracle_events_attested_total"), 1);
    assert_eq!(metric(&text, "oracle_event_attestation_failures_total"), 0);
    assert_eq!(
        metric(&text, r#"oracle_etl_runs_total{result="completed"}"#),
        1
    );
    assert_eq!(
        metric(&text, r#"oracle_etl_runs_total{result="failed"}"#),
        0
    );
    assert_eq!(metric(&text, "oracle_etl_lease_held"), 1);
    assert!(metric(&text, "oracle_last_etl_completed_timestamp_seconds") > 0);
}

#[tokio::test]
async fn when_nobody_scores_the_refund_outcome_is_attested() {
    let test_app = app_with_weather().await;
    let (event, _) = event_with_entries(
        &test_app,
        vec![
            vec![pick("KORD", "temp_high", "Under")],
            vec![pick("KORD", "temp_low", "Over")],
            vec![pick("KSAW", "temp_high", "Over")],
        ],
    )
    .await;
    test_app.clock.set(event.signing_date);
    test_app.run_etl().await;
    let signed = fetch(&test_app, event.id).await;
    assert_attests(&test_app, &signed, &[0, 1, 2]);
    let refund = signed.event_announcement.locking_points.last().unwrap();
    assert_eq!(signed.attestation.unwrap().base_point_mul(), *refund);
}

#[tokio::test]
async fn an_empty_window_blocks_instead_of_attesting_a_refund() {
    let mut weather = MockWeatherAccess::new();
    set_forecasts(&mut weather, |request, _| {
        Ok(forecasts_in_window(
            request,
            &[("KORD", 70, 50, 10), ("KSAW", 40, 30, 5)],
        ))
    });
    set_observations(&mut weather, |_, _| Ok(vec![]));
    let app = spawn_app(Arc::new(weather)).await;
    let (event, _) = event_with_entries(
        &app,
        vec![
            vec![pick("KORD", "temp_high", "Over")],
            vec![pick("KORD", "temp_high", "Under")],
            vec![pick("KORD", "temp_high", "Par")],
        ],
    )
    .await;
    app.clock.set(event.signing_date);
    let summary = app.oracle.etl_data(1).await.unwrap();
    assert_eq!(summary.failed, 1);
    assert_eq!(summary.attested, 0);
    let blocked = fetch(&app, event.id).await;
    assert!(blocked.attestation.is_none());
    assert!(
        blocked
            .entries
            .iter()
            .all(|entry| entry.base_score.is_none())
    );
    let block = blocked.settlement_block.unwrap();
    assert_eq!(block.code, "incomplete_readings");
    assert!(block.message.contains("KORD/temp_high"));
    assert!(block.message.contains("KSAW/wind_speed"));
    // The public pages say the event is not signed, and nothing about why:
    // the hold is the operator's, in the API and the logs.
    let (_, body) = app.get(&format!("/events/{}", event.id)).await;
    let html = String::from_utf8(body.to_vec()).unwrap();
    assert!(html.contains("Not signed."), "{html}");
    assert!(html.contains("role=\"status\""));
    let (status, body) = app.get("/events").await;
    assert_eq!(status, StatusCode::OK);
    let list = String::from_utf8(body.to_vec()).unwrap();
    for (page, name) in [(&html, "detail"), (&list, "list")] {
        for warning in ["Settlement blocked", "KORD/temp_high", "role=\"alert\""] {
            assert!(!page.contains(warning), "{warning} on the {name} page");
        }
    }
    for (path, target) in [
        (format!("/events/{}", event.id), "main#main-content"),
        ("/events".to_string(), "div#events-list"),
    ] {
        let (status, body) = app
            .send(
                Request::get(path)
                    .header("hx-request", "true")
                    .header("hx-target", target)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(status, StatusCode::OK);
        let fragment = String::from_utf8(body.to_vec()).unwrap();
        assert!(!fragment.contains("<!DOCTYPE html>"));
        assert!(!fragment.contains("Settlement blocked"));
        assert!(!fragment.contains("KORD/temp_high"));
    }
    let summaries: Vec<oracle::EventSummary> = app.get_json("/oracle/events").await;
    assert_eq!(summaries[0].settlement_block, Some(block));
}

/// A quality failure must preserve the previous provisional values without
/// allowing those values, or an artificial no-data refund, to be signed.
async fn quality_failure_blocks_stale_scores(
    failure: fn() -> oracle::weather_data::Error,
    code: &str,
    message: &str,
) {
    let phase = Arc::new(AtomicU8::new(0));
    let mut weather = MockWeatherAccess::new();
    set_forecasts(&mut weather, |request, _| {
        Ok(forecasts_in_window(
            request,
            &[("KORD", 70, 50, 10), ("KSAW", 40, 30, 5)],
        ))
    });
    let observation_phase = phase.clone();
    set_observations(&mut weather, move |_, _| {
        match observation_phase.load(Ordering::SeqCst) {
            0 => Ok(vec![
                observation("KORD", 75.0, 50.0, 10),
                observation("KSAW", 40.0, 29.4, 8),
            ]),
            1 => Err(failure()),
            _ => Ok(vec![
                observation("KORD", 65.0, 50.0, 10),
                observation("KSAW", 40.0, 29.4, 8),
            ]),
        }
    });
    let app = spawn_app(Arc::new(weather)).await;
    let (event, _) = event_with_entries(
        &app,
        vec![
            vec![pick("KORD", "temp_high", "Over")],
            vec![pick("KORD", "temp_high", "Under")],
            vec![pick("KORD", "temp_high", "Par")],
        ],
    )
    .await;
    app.clock
        .set(event.start_observation_date + Duration::hours(1));
    app.run_etl().await;
    let provisional = fetch(&app, event.id).await;
    assert_eq!(provisional.entries[0].base_score, Some(10));

    phase.store(1, Ordering::SeqCst);
    app.clock.set(event.signing_date);
    for pass in 1..=2 {
        if pass == 2 {
            // A blocked event rests between checks, then is read again.
            let resting = app.oracle.etl_data(pass).await.unwrap();
            assert_eq!((resting.failed, resting.attested), (0, 0));
            assert_eq!((resting.skipped_backed_off, resting.refreshed), (1, 0));
            app.clock.set(event.signing_date + Duration::minutes(15));
        }
        let summary = app.oracle.etl_data(pass).await.unwrap();
        assert_eq!(summary.failed, 1);
        assert_eq!(summary.attested, 0);
        let blocked = fetch(&app, event.id).await;
        assert!(blocked.attestation.is_none());
        assert_eq!(blocked.status, EventStatus::Completed);
        assert_eq!(blocked.readings, provisional.readings);
        assert_eq!(blocked.entries, provisional.entries);
        let block = blocked.settlement_block.as_ref().unwrap();
        assert_eq!(block.code, code);
        assert!(block.message.contains(message), "{}", block.message);
    }

    // A later audited result must be scored again before signing. The
    // formerly losing Under entry now wins; old provisional scores cannot.
    // The second failure doubled the rest, so the event is read 30 minutes
    // after it, not sooner.
    phase.store(2, Ordering::SeqCst);
    app.clock.set(event.signing_date + Duration::minutes(44));
    let resting = app.oracle.etl_data(3).await.unwrap();
    assert_eq!((resting.skipped_backed_off, resting.refreshed), (1, 0));
    app.clock.set(event.signing_date + Duration::minutes(45));
    let summary = app.oracle.etl_data(3).await.unwrap();
    assert_eq!(summary.failed, 0);
    assert_eq!(summary.attested, 1);
    let signed = fetch(&app, event.id).await;
    assert_attests(&app, &signed, &[1]);
    assert!(signed.settlement_block.is_none());
}

#[tokio::test]
async fn rejected_observations_block_attestation_and_stale_scores() {
    quality_failure_blocks_stale_scores(
        || oracle::weather_data::Error::DataQuality {
            rejected_reports: 1,
            unverified_reports: 1,
        },
        "data_quality",
        "1 rejected reports, 1 unverified reports",
    )
    .await;
}

/// Unverified reports drop out of their metrics; only a gap they leave blocks.
#[tokio::test]
async fn unverified_observations_that_leave_a_gap_block_attestation_and_stale_scores() {
    quality_failure_blocks_stale_scores(
        || oracle::weather_data::Error::ObservationCoverage {
            stations: vec!["KORD".into()],
            reason: "usable reports for KORD/temp_high have a gap longer than 90 minutes, or none inside the scoring window (1 unverified reports left out)".into(),
        },
        "source_unavailable",
        "KORD/temp_high",
    )
    .await;
}

/// Forecasts from the fixture; observations read by the production reader
/// from files laid out as the daemon publishes them.
struct PublishedObservations {
    forecasts: MockWeatherAccess,
    observations: oracle::weather_data::WeatherAccess,
    _directory: tempfile::TempDir,
}

#[async_trait::async_trait]
impl oracle::WeatherData for PublishedObservations {
    async fn forecasts_data(
        &self,
        req: &ForecastRequest,
        station_ids: Vec<String>,
    ) -> Result<Vec<Forecast>, oracle::weather_data::Error> {
        self.forecasts.forecasts_data(req, station_ids).await
    }

    async fn settlement_forecasts(
        &self,
        req: &ForecastRequest,
        station_ids: Vec<String>,
    ) -> Result<Vec<oracle::weather_data::SettlementValue>, oracle::weather_data::Error> {
        self.forecasts.settlement_forecasts(req, station_ids).await
    }

    async fn forecast_assessment(
        &self,
        req: &ForecastRequest,
        station_ids: Vec<String>,
    ) -> Result<Vec<oracle::weather_data::ForecastAssessment>, oracle::weather_data::Error> {
        self.forecasts.forecast_assessment(req, station_ids).await
    }

    async fn observation_data(
        &self,
        req: &oracle::ObservationRequest,
        station_ids: Vec<String>,
    ) -> Result<Vec<Observation>, oracle::weather_data::Error> {
        self.observations.observation_data(req, station_ids).await
    }

    async fn settlement_observations(
        &self,
        req: &oracle::ObservationRequest,
        station_ids: Vec<String>,
        required_collected_after: time::OffsetDateTime,
        metrics: &[String],
    ) -> Result<Vec<oracle::weather_data::SettlementObservation>, oracle::weather_data::Error> {
        self.observations
            .settlement_observations(req, station_ids, required_collected_after, metrics)
            .await
    }

    async fn observation_quality(
        &self,
        req: &oracle::ObservationRequest,
        station_ids: Vec<String>,
        metrics: &[String],
    ) -> Result<oracle::weather_data::ObservationQuality, oracle::weather_data::Error> {
        self.observations
            .observation_quality(req, station_ids, metrics)
            .await
    }

    async fn daily_observations(
        &self,
        req: &oracle::ObservationRequest,
        station_ids: Vec<String>,
    ) -> Result<Vec<oracle::DailyObservation>, oracle::weather_data::Error> {
        self.observations.daily_observations(req, station_ids).await
    }

    async fn stations(&self) -> Result<Vec<oracle::Station>, oracle::weather_data::Error> {
        self.observations.stations().await
    }
}

/// An app whose event, created at `now`, is read from half-hourly
/// validated KORD and KSAW reports with a collection receipt requested
/// after signing. KORD reads 60 °F with a 70 °F high, a 50 °F low and 10 kt
/// of wind, KSAW 35 °F with a 40 °F high, a 30 °F low and 5 kt, as
/// forecast. Halfway through, the daemon could not verify KORD's
/// temperature of 75 °F, reported with 25 kt of wind. The KORD reports
/// `missing` minutes after the start are absent.
async fn app_with_published_observations(
    now: time::OffsetDateTime,
    missing: &[i64],
) -> (TestApp, Event) {
    let mut forecasts = MockWeatherAccess::new();
    set_forecasts(&mut forecasts, |request, _| {
        Ok(forecasts_in_window(
            request,
            &[("KORD", 70, 50, 10), ("KSAW", 40, 30, 5)],
        ))
    });
    let directory = tempfile::tempdir().unwrap();
    let request = event_at(now);
    let (start, end) = (request.start_observation_date, request.end_observation_date);
    let mut rows = Vec::new();
    for station in ["KORD", "KSAW"] {
        let mut time = start - Duration::hours(1);
        while time <= end + Duration::hours(1) {
            let offset = time - start;
            let (temperature, wind, status) = match (station, offset.whole_minutes()) {
                ("KORD", minutes) if missing.contains(&minutes) => {
                    time += Duration::minutes(30);
                    continue;
                }
                ("KORD", 720) => (75, 25, "unverified"),
                ("KORD", 360) => (70, 10, "validated"),
                ("KORD", 1080) => (50, 10, "validated"),
                ("KORD", _) => (60, 10, "validated"),
                (_, 360) => (40, 5, "validated"),
                (_, 1080) => (30, 5, "validated"),
                _ => (35, 5, "validated"),
            };
            let (reason, metrics) = if status == "validated" {
                ("NULL", "NULL")
            } else {
                (
                    "'no unambiguous raw METAR temperature evidence'",
                    "'temperature'",
                )
            };
            rows.push(format!(
                "('{station}', '{}', {temperature}, {wind}, '{status}', {reason}, {metrics})",
                time.format(&Rfc3339).unwrap()
            ));
            time += Duration::minutes(30);
        }
    }
    let requested = request.signing_date + Duration::minutes(1);
    let receipt = json!({
        "version": "awc-history-v1", "interval": "closed", "batches": [{
            "station_ids": ["KORD", "KSAW"],
            "window_start": (start - Duration::hours(2)).format(&Rfc3339).unwrap(),
            "window_end": (end + Duration::hours(1)).format(&Rfc3339).unwrap(),
            "requested_at": requested.format(&Rfc3339).unwrap(),
            "completed_at": (requested + Duration::minutes(1)).format(&Rfc3339).unwrap(),
            "status": "complete",
            "source_url": "https://aviationweather.gov/api/data/metar?ids=KORD,KSAW&format=xml",
            "source_sha256": "a".repeat(64), "response_status": 200,
            "response_count": rows.len(), "report_count": rows.len(), "error": null
        }]
    });
    let published = requested + Duration::minutes(2);
    let day = directory.path().join(published.date().to_string());
    std::fs::create_dir_all(&day).unwrap();
    let path = day.join(format!(
        "observations_{}.parquet",
        published.format(&Rfc3339).unwrap()
    ));
    duckdb::Connection::open_in_memory()
        .unwrap()
        .execute_batch(&format!(
            "COPY (
                SELECT station_id, generated_at, temperature_value::DOUBLE AS temperature_value,
                    'fahrenheit' AS temperature_unit_code, wind_speed::BIGINT AS wind_speed,
                    'knots' AS wind_speed_unit_code, 'METAR' AS metar_type,
                    'METAR ' || station_id || ' AUTO 10SM' AS raw_text,
                    quality_status, 'metar-consistency-v1' AS validation_version,
                    quality_reason, quality_metrics
                FROM (VALUES {}) AS reports(station_id, generated_at, temperature_value,
                    wind_speed, quality_status, quality_reason, quality_metrics)
            ) TO '{}' (FORMAT PARQUET, KV_METADATA {{observation_coverage: '{receipt}'}})",
            rows.join(", "),
            path.display()
        ))
        .unwrap();
    let observations = oracle::weather_data::WeatherAccess::new(Arc::new(
        oracle::file_access::FileAccess::new(directory.path().to_string_lossy().into_owned()),
    ));
    let app = spawn_app(Arc::new(PublishedObservations {
        forecasts,
        observations,
        _directory: directory,
    }))
    .await;
    app.clock.set(now);
    let (status, body) = app.create_event(&request).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    (app, serde_json::from_slice(&body).unwrap())
}

/// Picks that tell apart the unverified report's temperature and wind being
/// used or left out: with the rule, 30, 20 and 10 points.
fn temperature_and_wind_picks(event: &Event) -> Vec<Value> {
    [
        ("Par", "Over"),
        // Wins if the report's wind were dropped too.
        ("Par", "Par"),
        // Wins if its 75 °F were the high.
        ("Over", "Over"),
    ]
    .map(|(high, wind)| {
        json!({
            "id": Uuid::now_v7(), "event_id": event.id,
            "picks": [pick("KORD", "temp_high", high), pick("KORD", "wind_speed", wind)]
        })
    })
    .to_vec()
}

/// Event 01a0e83b was held past signing by one unverified report among
/// many validated ones.
#[tokio::test]
async fn an_unverified_report_drops_out_of_the_metrics_it_affects() {
    // Collection receipts must predate the real clock.
    let now = (time::OffsetDateTime::now_utc() - Duration::days(3))
        .replace_minute(0)
        .unwrap()
        .replace_second(0)
        .unwrap()
        .replace_nanosecond(0)
        .unwrap();
    let (app, event) = app_with_published_observations(now, &[]).await;
    let entries = temperature_and_wind_picks(&event);
    assert_eq!(
        app.submit_entries(event.id, json!({"event_id": event.id, "entries": entries}))
            .await
            .0,
        StatusCode::OK
    );
    app.clock.set(event.signing_date);
    let summary = app.oracle.etl_data(1).await.unwrap();
    assert_eq!((summary.failed, summary.attested), (0, 1));
    let signed = fetch(&app, event.id).await;
    let base_scores: Vec<Option<i64>> = signed.entries.iter().map(|e| e.base_score).collect();
    assert_eq!(base_scores, vec![Some(30), Some(20), Some(10)]);
    assert_attests(&app, &signed, &[0]);
    assert!(signed.settlement_block.is_none());

    // Without the reports either side, the drop-out leaves a two-hour gap
    // in KORD's temperatures: one missed hourly report, which a day-long
    // window tolerates. The same entries win.
    let (app, event) = app_with_published_observations(now, &[690, 750]).await;
    let entries = temperature_and_wind_picks(&event);
    assert_eq!(
        app.submit_entries(event.id, json!({"event_id": event.id, "entries": entries}))
            .await
            .0,
        StatusCode::OK
    );
    app.clock.set(event.signing_date);
    let summary = app.oracle.etl_data(1).await.unwrap();
    assert_eq!((summary.failed, summary.attested), (0, 1));
    assert_attests(&app, &fetch(&app, event.id).await, &[0]);

    // Without three hours of reports either side, the gap is four and a
    // half hours, longer than a day-long window tolerates, and the block
    // names it.
    let (app, event) =
        app_with_published_observations(now, &[600, 630, 660, 690, 750, 780, 810]).await;
    let entries = temperature_and_wind_picks(&event);
    assert_eq!(
        app.submit_entries(event.id, json!({"event_id": event.id, "entries": entries}))
            .await
            .0,
        StatusCode::OK
    );
    app.clock.set(event.signing_date);
    let summary = app.oracle.etl_data(1).await.unwrap();
    assert_eq!((summary.failed, summary.attested), (1, 0));
    let blocked = fetch(&app, event.id).await;
    assert!(blocked.attestation.is_none());
    let block = blocked.settlement_block.unwrap();
    assert_eq!(block.code, "source_unavailable");
    for named in [
        "KORD/temp_high",
        "KORD/temp_low",
        "1 unverified reports",
        "a 270-minute gap",
    ] {
        assert!(block.message.contains(named), "{}", block.message);
    }
    assert!(!block.message.contains("KSAW"), "{}", block.message);
    let text = app.metrics().await;
    assert_eq!(metric(&text, "oracle_events_blocked_on_source_coverage"), 1);
}

/// Fixture weather that counts how often a pass reads it.
async fn app_with_counted_weather() -> (TestApp, Arc<AtomicUsize>) {
    let reads = Arc::new(AtomicUsize::new(0));
    let mut weather = MockWeatherAccess::new();
    let forecast_reads = reads.clone();
    set_forecasts(&mut weather, move |request, _| {
        forecast_reads.fetch_add(1, Ordering::SeqCst);
        Ok(forecasts_in_window(
            request,
            &[("KORD", 70, 50, 10), ("KSAW", 40, 30, 5)],
        ))
    });
    let observation_reads = reads.clone();
    set_observations(&mut weather, move |_, _| {
        observation_reads.fetch_add(1, Ordering::SeqCst);
        Ok(vec![
            observation("KORD", 75.0, 50.0, 10),
            observation("KSAW", 40.0, 29.4, 8),
        ])
    });
    (spawn_app(Arc::new(weather)).await, reads)
}

/// An event that reaches its signing date without entries is closed once,
/// with a null attestation, and no later pass reads it.
#[tokio::test]
async fn events_without_entries_are_settled_once_and_never_signed() {
    let (test_app, reads) = app_with_counted_weather().await;
    let (status, body) = test_app.create_event(&event_at(test_app.clock.now())).await;
    assert_eq!(status, StatusCode::OK);
    let event: Event = serde_json::from_slice(&body).unwrap();
    assert!(event.settled_without_entries_at.is_none());
    test_app.clock.set(event.signing_date);
    let summary = test_app.oracle.etl_data(1).await.unwrap();
    assert_eq!(summary.settled_without_entries, 1);
    assert_eq!((summary.attested, summary.failed), (0, 0));
    let unsigned = fetch(&test_app, event.id).await;
    assert!(unsigned.attestation.is_none());
    assert_eq!(unsigned.status, EventStatus::Completed);
    assert_eq!(
        unsigned
            .settled_without_entries_at
            .map(|at| at.unix_timestamp()),
        Some(event.signing_date.unix_timestamp())
    );
    assert_eq!(unsigned.weather.len(), 2, "the last readings stay on show");
    // The coordinator's poll reads a null attestation, as before.
    let (_, body) = test_app.get(&format!("/oracle/events/{}", event.id)).await;
    let raw: Value = serde_json::from_slice(&body).unwrap();
    assert!(raw["attestation"].is_null());
    assert_eq!(raw["status"], "Completed");
    assert!(raw["settled_without_entries_at"].is_string());
    let (_, body) = test_app.get(&format!("/events/{}", event.id)).await;
    let html = String::from_utf8(body.to_vec()).unwrap();
    assert!(html.contains("Not signed."), "{html}");

    let read = reads.load(Ordering::SeqCst);
    test_app.clock.set(event.signing_date + Duration::hours(1));
    let summary = test_app.oracle.etl_data(2).await.unwrap();
    assert_eq!(summary, oracle::oracle::EtlSummary::default());
    assert_eq!(reads.load(Ordering::SeqCst), read);
}

/// A source that cannot be read does not keep a no-entry event open.
#[tokio::test]
async fn a_failing_source_does_not_keep_an_event_without_entries_open() {
    let mut weather = MockWeatherAccess::new();
    set_forecasts(&mut weather, |_, _| {
        Err(oracle::weather_data::Error::InvalidStationId("KORD".into()))
    });
    set_observations(&mut weather, |_, _| Ok(vec![]));
    let test_app = spawn_app(Arc::new(weather)).await;
    let (status, body) = test_app.create_event(&event_at(test_app.clock.now())).await;
    assert_eq!(status, StatusCode::OK);
    let event: Event = serde_json::from_slice(&body).unwrap();
    test_app
        .clock
        .set(event.start_observation_date + Duration::hours(1));
    let summary = test_app.oracle.etl_data(1).await.unwrap();
    assert_eq!(summary.failed, 1);
    assert!(fetch(&test_app, event.id).await.settlement_block.is_some());

    test_app.clock.set(event.signing_date);
    let summary = test_app.oracle.etl_data(2).await.unwrap();
    assert_eq!((summary.settled_without_entries, summary.failed), (1, 0));
    let settled = fetch(&test_app, event.id).await;
    assert!(settled.settled_without_entries_at.is_some());
    assert!(settled.attestation.is_none());
    assert!(settled.settlement_block.is_none());
}

/// A live event costs a pass nothing: its source is not read until its
/// observation window opens.
#[tokio::test]
async fn a_live_event_is_not_read_from_its_source() {
    let (test_app, reads) = app_with_counted_weather().await;
    let (event, _) = event_with_entries(
        &test_app,
        vec![
            vec![pick("KORD", "temp_high", "Over")],
            vec![pick("KORD", "temp_high", "Under")],
            vec![pick("KORD", "temp_high", "Par")],
        ],
    )
    .await;
    let created = reads.load(Ordering::SeqCst);
    test_app
        .clock
        .set(event.start_observation_date - Duration::SECOND);
    let summary = test_app.oracle.etl_data(1).await.unwrap();
    assert_eq!((summary.skipped_live, summary.refreshed), (1, 0));
    assert_eq!(reads.load(Ordering::SeqCst), created);
    assert!(fetch(&test_app, event.id).await.readings.is_empty());

    test_app.clock.set(event.start_observation_date);
    let summary = test_app.oracle.etl_data(2).await.unwrap();
    assert_eq!((summary.skipped_live, summary.refreshed), (0, 1));
    assert!(reads.load(Ordering::SeqCst) > created);
    assert!(!fetch(&test_app, event.id).await.readings.is_empty());
}

/// A running event's readings are refreshed at most every 15 minutes,
/// however often a pass runs.
#[tokio::test]
async fn a_running_event_is_refreshed_every_fifteen_minutes() {
    let (test_app, reads) = app_with_counted_weather().await;
    let (event, _) = event_with_entries(
        &test_app,
        vec![
            vec![pick("KORD", "temp_high", "Over")],
            vec![pick("KORD", "temp_high", "Under")],
            vec![pick("KORD", "temp_high", "Par")],
        ],
    )
    .await;
    let running = event.start_observation_date + Duration::hours(1);
    test_app.clock.set(running);
    let summary = test_app.oracle.etl_data(1).await.unwrap();
    assert_eq!((summary.refreshed, summary.skipped_fresh), (1, 0));
    let refreshed = reads.load(Ordering::SeqCst);

    test_app.clock.set(running + Duration::minutes(14));
    let summary = test_app.oracle.etl_data(2).await.unwrap();
    assert_eq!((summary.refreshed, summary.skipped_fresh), (0, 1));
    assert_eq!(reads.load(Ordering::SeqCst), refreshed);

    test_app.clock.set(running + Duration::minutes(15));
    let summary = test_app.oracle.etl_data(3).await.unwrap();
    assert_eq!((summary.refreshed, summary.skipped_fresh), (1, 0));
    assert!(reads.load(Ordering::SeqCst) > refreshed);
}

/// Each failure in a row doubles an event's rest, and a success ends it.
#[tokio::test]
async fn a_failing_event_is_read_less_and_less_often() {
    let failing = Arc::new(AtomicBool::new(true));
    let mut weather = MockWeatherAccess::new();
    let forecasts_failing = failing.clone();
    set_forecasts(&mut weather, move |request, _| {
        if forecasts_failing.load(Ordering::SeqCst) {
            return Err(oracle::weather_data::Error::InvalidStationId("KORD".into()));
        }
        Ok(forecasts_in_window(
            request,
            &[("KORD", 70, 50, 10), ("KSAW", 40, 30, 5)],
        ))
    });
    set_observations(&mut weather, |_, _| {
        Ok(vec![
            observation("KORD", 75.0, 50.0, 10),
            observation("KSAW", 40.0, 29.4, 8),
        ])
    });
    let test_app = spawn_app(Arc::new(weather)).await;
    let (event, _) = event_with_entries(
        &test_app,
        vec![
            vec![pick("KORD", "temp_high", "Over")],
            vec![pick("KORD", "temp_high", "Under")],
            vec![pick("KORD", "temp_high", "Par")],
        ],
    )
    .await;
    let mut now = event.signing_date;
    for (pass, rest) in [15, 30, 60, 120].into_iter().enumerate() {
        test_app.clock.set(now);
        let summary = test_app.oracle.etl_data(pass as u64).await.unwrap();
        assert_eq!((summary.failed, summary.skipped_backed_off), (1, 0));
        test_app
            .clock
            .set(now + Duration::minutes(rest) - Duration::SECOND);
        let resting = test_app.oracle.etl_data(pass as u64).await.unwrap();
        assert_eq!((resting.failed, resting.skipped_backed_off), (0, 1));
        now += Duration::minutes(rest);
    }

    failing.store(false, Ordering::SeqCst);
    test_app.clock.set(now);
    let summary = test_app.oracle.etl_data(9).await.unwrap();
    assert_eq!((summary.attested, summary.failed), (1, 0));
    assert!(fetch(&test_app, event.id).await.settlement_block.is_none());
}

#[tokio::test]
async fn one_failing_event_does_not_block_the_others() {
    let mut weather = MockWeatherAccess::new();
    set_forecasts(&mut weather, |request, _| {
        if request.station_ids.contains("KMSP") {
            Err(oracle::weather_data::Error::InvalidStationId("KMSP".into()))
        } else {
            Ok(forecasts_in_window(
                request,
                &[("KORD", 70, 50, 10), ("KSAW", 40, 30, 5)],
            ))
        }
    });
    set_observations(&mut weather, |_, _| {
        Ok(vec![
            observation("KORD", 75.0, 50.0, 10),
            observation("KSAW", 40.0, 29.4, 8),
        ])
    });
    let test_app = spawn_app(Arc::new(weather)).await;
    let mut failing = event_at(test_app.clock.now());
    failing.locations = vec!["KMSP".into()];
    failing.number_of_values_per_entry = 1;
    assert_eq!(test_app.create_event(&failing).await.0, StatusCode::OK);
    let (event, _) = event_with_entries(
        &test_app,
        vec![
            vec![pick("KORD", "temp_high", "Over")],
            vec![pick("KORD", "temp_high", "Under")],
            vec![pick("KORD", "temp_high", "Par")],
        ],
    )
    .await;
    test_app
        .clock
        .set(event.start_observation_date + Duration::hours(1));
    let summary = test_app.oracle.etl_data(1).await.unwrap();
    assert_eq!((summary.failed, summary.refreshed), (1, 2));
    let scored = fetch(&test_app, event.id).await;
    assert_eq!(scored.entries[0].base_score, Some(10));
    // The failing event has no entries, so it is closed rather than read.
    test_app.clock.set(event.signing_date);
    let summary = test_app.oracle.etl_data(2).await.unwrap();
    assert_eq!(summary.failed, 0);
    assert_eq!(summary.attested, 1);
    assert_attests(&test_app, &fetch(&test_app, event.id).await, &[0]);
}

#[tokio::test]
async fn forecast_revisions_during_the_event_do_not_change_the_baseline_or_scores() {
    let revised = Arc::new(AtomicBool::new(false));
    let mut weather = MockWeatherAccess::new();
    let forecast_revised = revised.clone();
    set_forecasts(&mut weather, move |request, _| {
        let start = request.start.unwrap();
        // Settlement looks a week back for the latest publication before the
        // event; provisional readings only the last few hours.
        let generated_start = request.generated_start.unwrap();
        assert!(generated_start >= start - Duration::days(7) && generated_start < start);
        assert_eq!(
            request.generated_end,
            Some(start - Duration::nanoseconds(1))
        );
        // A query without the pre-event cutoff would now see the revised
        // 75°F forecast and change the winner from Over to Par.
        let high = if forecast_revised.load(Ordering::SeqCst)
            && request.generated_end.is_none_or(|end| end >= start)
        {
            75
        } else {
            70
        };
        Ok(forecasts_in_window(
            request,
            &[("KORD", high, 50, 10), ("KSAW", 40, 30, 5)],
        ))
    });
    set_observations(&mut weather, |request, _| {
        let start = request.start.unwrap();
        let end = start + Duration::hours(24);
        assert!(request.end == Some(end) || request.end == Some(end - Duration::nanoseconds(1)));
        Ok(vec![
            observation("KORD", 75.0, 50.0, 10),
            observation("KSAW", 40.0, 29.4, 8),
        ])
    });
    let app = spawn_app(Arc::new(weather)).await;
    let (event, _) = event_with_entries(
        &app,
        vec![
            vec![pick("KORD", "temp_high", "Over")],
            vec![pick("KORD", "temp_high", "Par")],
            vec![pick("KORD", "temp_high", "Under")],
        ],
    )
    .await;
    app.clock
        .set(event.start_observation_date + Duration::hours(1));
    app.run_etl().await;
    let before = fetch(&app, event.id).await;
    let scores: Vec<_> = before
        .entries
        .iter()
        .map(|entry| entry.base_score)
        .collect();
    assert_eq!(scores, vec![Some(10), Some(0), Some(0)]);
    assert_eq!(before.weather[0].forecasted.temp_high, 70);

    revised.store(true, Ordering::SeqCst);
    app.clock.set(event.signing_date);
    app.run_etl().await;
    let after = fetch(&app, event.id).await;
    assert_eq!(
        after
            .entries
            .iter()
            .map(|entry| entry.base_score)
            .collect::<Vec<_>>(),
        scores
    );
    assert_eq!(after.weather[0].forecasted.temp_high, 70);
    assert_attests(&app, &after, &[0]);
}

#[tokio::test]
async fn equal_scores_across_a_ten_second_boundary_attest_the_earlier_entry() {
    let app = app_with_weather().await;
    let boundary = app.clock.now().unix_timestamp() as u64 / 10 * 10_000;
    let entry_id = |millis: u64| {
        Uuid::new_v7(Timestamp::from_unix(
            NoContext,
            millis / 1000,
            (millis % 1000) as u32 * 1_000_000,
        ))
    };
    let ids = vec![
        entry_id(boundary - 1),
        entry_id(boundary),
        entry_id(boundary + 1),
    ];
    let (event, ids) = event_with_entry_ids(
        &app,
        vec![
            vec![pick("KORD", "temp_high", "Over")],
            vec![pick("KORD", "temp_high", "Over")],
            vec![pick("KORD", "temp_high", "Under")],
        ],
        ids,
    )
    .await;
    app.clock.set(event.signing_date);
    app.run_etl().await;
    let signed = fetch(&app, event.id).await;
    assert_eq!(signed.entry_ids, ids);
    assert_eq!(signed.entries[0].base_score, Some(10));
    assert_eq!(signed.entries[1].base_score, Some(10));
    assert_eq!(signed.entries[0].score, signed.entries[1].score);
    assert_attests(&app, &signed, &[0]);
}

#[tokio::test]
async fn a_missing_station_or_metric_cannot_be_scored_as_zero() {
    for missing_case in 0..3 {
        let mut weather = MockWeatherAccess::new();
        set_forecasts(&mut weather, |request, _| {
            Ok(forecasts_in_window(
                request,
                &[("KORD", 70, 50, 10), ("KSAW", 40, 30, 5)],
            ))
        });
        set_observations(&mut weather, move |_, _| {
            let mut rows = vec![observation("KORD", 75.0, 50.0, 10)];
            if missing_case != 0 {
                let mut station = observation("KSAW", 40.0, 29.4, 8);
                if missing_case == 1 {
                    station.wind_speed = None;
                } else {
                    station.temp_high = f64::NAN;
                }
                rows.push(station);
            }
            Ok(rows)
        });
        let app = spawn_app(Arc::new(weather)).await;
        let (event, _) = event_with_entries(
            &app,
            vec![
                vec![pick("KORD", "temp_high", "Over")],
                vec![pick("KORD", "temp_high", "Under")],
                vec![pick("KORD", "temp_high", "Par")],
            ],
        )
        .await;
        app.clock.set(event.signing_date);
        let summary = app.oracle.etl_data(1).await.unwrap();
        assert_eq!(summary.failed, 1);
        assert_eq!(summary.attested, 0);
        let blocked = fetch(&app, event.id).await;
        assert!(blocked.attestation.is_none());
        let metric = if missing_case == 2 {
            "KSAW/temp_high"
        } else {
            "KSAW/wind_speed"
        };
        assert!(blocked.settlement_block.unwrap().message.contains(metric));
    }
}

#[tokio::test]
async fn strict_forecast_failure_preserves_provisional_scores() {
    let mut weather = MockWeatherAccess::new();
    weather
        .expect_forecast_assessment()
        .returning(|request, _| {
            Ok(forecast_assessments(forecasts_in_window(
                request,
                &[("KORD", 70, 50, 10), ("KSAW", 40, 30, 5)],
            )))
        });
    weather
        .expect_settlement_forecasts()
        .returning(|_, _| Err(oracle::weather_data::Error::QualityUnavailable));
    weather.expect_observation_data().returning(|_, _| {
        Ok(vec![
            observation("KORD", 75.0, 50.0, 10),
            observation("KSAW", 40.0, 29.4, 8),
        ])
    });
    weather.expect_settlement_observations().times(0);
    let app = spawn_app(Arc::new(weather)).await;
    let (event, _) = event_with_entries(
        &app,
        vec![
            vec![pick("KORD", "temp_high", "Over")],
            vec![pick("KORD", "temp_high", "Under")],
            vec![pick("KORD", "temp_high", "Par")],
        ],
    )
    .await;
    app.clock
        .set(event.start_observation_date + Duration::hours(1));
    app.run_etl().await;
    let before = fetch(&app, event.id).await;
    app.clock.set(event.signing_date);
    let summary = app.oracle.etl_data(1).await.unwrap();
    assert_eq!(summary.failed, 1);
    assert_eq!(summary.attested, 0);
    let after = fetch(&app, event.id).await;
    assert_eq!(after.readings, before.readings);
    assert_eq!(after.entries, before.entries);
    assert!(after.attestation.is_none());
    assert_eq!(after.settlement_block.unwrap().code, "source_unavailable");
}

#[tokio::test]
async fn verified_precipitation_remains_eligible_for_scoring() {
    let mut weather = MockWeatherAccess::new();
    set_forecasts(&mut weather, |request, _| {
        Ok(forecasts_in_window(request, &[("KORD", 70, 50, 10)])
            .into_iter()
            .map(|mut row| {
                row.rain_amt = Some(0.25);
                row
            })
            .collect())
    });
    set_observations(&mut weather, |_, _| {
        let mut row = observation("KORD", 75.0, 50.0, 10);
        row.rain_amt = Some(0.75);
        Ok(vec![row])
    });
    let app = spawn_app(Arc::new(weather)).await;
    let mut request = event_at(app.clock.now());
    // Use one UTC day so the baseline has one native daily total.
    request.start_observation_date = request
        .start_observation_date
        .date()
        .next_day()
        .unwrap()
        .with_time(Time::MIDNIGHT)
        .assume_utc();
    request.end_observation_date = request.start_observation_date + Duration::days(1);
    request.signing_date = request.end_observation_date + Duration::hours(2);
    request.locations = vec!["KORD".into()];
    request.scoring_fields = Some(vec!["rain_amt".into()]);
    request.number_of_values_per_entry = 1;
    let (status, body) = app.create_event(&request).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let event: Event = serde_json::from_slice(&body).unwrap();
    let entries = ["Over", "Under", "Par"].map(|prediction| {
        json!({
            "id": Uuid::now_v7(), "event_id": event.id,
            "picks": [pick("KORD", "rain_amt", prediction)]
        })
    });
    assert_eq!(
        app.submit_entries(event.id, json!({"event_id": event.id, "entries": entries}))
            .await
            .0,
        StatusCode::OK
    );
    app.clock.set(event.signing_date);
    let summary = app.oracle.etl_data(1).await.unwrap();
    assert_eq!(summary.failed, 0);
    assert_eq!(summary.attested, 1);
    assert_attests(&app, &fetch(&app, event.id).await, &[0]);
}

/// A `lines` event copies the current lines when it is created and keeps
/// them. Each pick has one right answer, worth 10 points, and equal totals
/// go to the earlier entry.
#[tokio::test]
async fn lines_events_score_against_the_lines_they_were_created_with() {
    use oracle::{CreateEvent, lines::LineLevel, scoring::ScoringRules};
    let test_app = app_with_weather().await;
    let now = test_app.clock.now();
    let database = &test_app.state.database;
    database
        .replace_line_fits(
            "noaa_weather",
            24,
            vec![
                fitted_line(now, "KORD", "temp_high", -1.5, 1.5),
                fitted_line(now, "", "temp_high", -2.5, 0.5),
                fitted_line(now, "", "temp_low", -0.5, 2.5),
                fitted_line(now, "", "wind_speed", -1.5, 1.5),
            ],
        )
        .await
        .unwrap();

    let current: Value = test_app.get_json("/oracle/lines?targets=KORD,KSAW").await;
    assert_eq!(current["lines"].as_array().unwrap().len(), 6);
    assert_eq!(current["missing"], json!([]));

    let direction = CreateEvent {
        scoring_fields: Some(vec!["wind_direction".into()]),
        scoring_rules: Some(ScoringRules::Lines),
        ..event_at(now)
    };
    let (status, body) = test_app.create_event(&direction).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        String::from_utf8_lossy(&body).contains("wind_direction cannot be scored against lines")
    );

    let create = CreateEvent {
        scoring_rules: Some(ScoringRules::Lines),
        ..event_at(now)
    };
    let (status, body) = test_app.create_event(&create).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let event: Event = serde_json::from_slice(&body).unwrap();
    assert_eq!(event.scoring_rules, ScoringRules::Lines);
    assert_eq!(event.lines.len(), 6);
    let kord_high = event
        .lines
        .iter()
        .find(|line| line.target == "KORD" && line.metric == "temp_high")
        .unwrap();
    assert_eq!(kord_high.level, LineLevel::Station);
    let ksaw_high = event
        .lines
        .iter()
        .find(|line| line.target == "KSAW" && line.metric == "temp_high")
        .unwrap();
    assert_eq!(ksaw_high.level, LineLevel::Pooled);
    assert_eq!((ksaw_high.lower, ksaw_high.upper), (-2.5, 0.5));

    // Refitting afterwards does not move the event's lines.
    database
        .replace_line_fits(
            "noaa_weather",
            24,
            vec![fitted_line(now, "", "temp_high", -9.5, 9.5)],
        )
        .await
        .unwrap();
    assert_eq!(fetch(&test_app, event.id).await.lines, event.lines);

    // KORD misses +5 / 0 / 0 and KSAW 0 / -0.6 / +3 (high / low / wind).
    let ids: Vec<Uuid> = (0..3).map(|_| Uuid::now_v7()).collect();
    let picks = [
        // 10 (+5 is over 1.5) + 10 (-0.6 is under -0.5) = 20
        vec![
            pick("KORD", "temp_high", "Over"),
            pick("KSAW", "temp_low", "Under"),
        ],
        // 0 (not par) + 10 (0 is par) = 10
        vec![
            pick("KORD", "temp_high", "Par"),
            pick("KORD", "wind_speed", "Par"),
        ],
        // 10 + 10 = 20, the same as the first, which entered earlier
        vec![
            pick("KSAW", "wind_speed", "Over"),
            pick("KSAW", "temp_high", "Par"),
        ],
    ];
    let entries: Vec<Value> = ids
        .iter()
        .zip(picks)
        .map(|(id, picks)| json!({"id": id, "event_id": event.id, "picks": picks}))
        .collect();
    let (status, body) = test_app
        .submit_entries(event.id, json!({"event_id": event.id, "entries": entries}))
        .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));

    test_app
        .clock
        .set(event.start_observation_date + Duration::hours(1));
    test_app.run_etl().await;
    let running = fetch(&test_app, event.id).await;
    let base_scores: Vec<Option<i64>> = running.entries.iter().map(|e| e.base_score).collect();
    assert_eq!(base_scores, vec![Some(20), Some(10), Some(20)]);

    test_app.clock.set(event.signing_date);
    test_app.run_etl().await;
    let signed = fetch(&test_app, event.id).await;
    assert_eq!(signed.status, EventStatus::Signed);
    assert_attests(&test_app, &signed, &[0]);
}

/// Showdown events freeze lines like `lines`, require one 2× Captain pick per
/// entry, score in granular integer tenths, and sign a statement with
/// `scoring_rules = "showdown"`.
#[tokio::test]
async fn showdown_event_scores_granular_tenths_and_doubles_captain() {
    use oracle::{CreateEvent, Event, EventStatus, scoring::ScoringRules};
    let test_app = app_with_weather().await;
    let now = test_app.clock.now();
    let database = &test_app.state.database;
    database
        .replace_line_fits(
            "noaa_weather",
            24,
            vec![
                fitted_line(now, "KORD", "temp_high", -1.5, 1.5),
                fitted_line(now, "", "temp_high", -2.5, 0.5),
                fitted_line(now, "", "temp_low", -0.5, 1.5),
                fitted_line(now, "", "wind_speed", -1.5, 1.5),
            ],
        )
        .await
        .unwrap();

    let create = CreateEvent {
        scoring_rules: Some(ScoringRules::Showdown),
        ..event_at(now)
    };
    let (status, body) = test_app.create_event(&create).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let event: Event = serde_json::from_slice(&body).unwrap();
    assert_eq!(event.scoring_rules, ScoringRules::Showdown);
    assert_eq!(event.lines.len(), 6);

    // KORD misses +5 / 0 / 0 and KSAW 0 / -0.6 / +3 (high / low / wind).
    // Entry 0: KORD temp_high Over (half=1.5, 3.5 past 1.5 -> +29 => 129), KSAW temp_low Under (captain: half=1.0, 0.1 past -0.5 -> +1 => 101*2=202). Total = 331.
    // Entry 1: KORD temp_high Par (0), KORD wind_speed Par (captain: mid=0.0, miss=0.0 -> 150*2=300). Total = 300.
    // Entry 2: KSAW wind_speed Over (captain: half=1.5, 1.5 past 1.5 -> +13 => 113*2=226), KSAW temp_high Par (mid=-1.0, half=1.5, |0 - -1|=1.0 -> +17 => 117). Total = 343.
    let ids: Vec<Uuid> = (0..3).map(|_| Uuid::now_v7()).collect();
    let entries = vec![
        json!({
            "id": ids[0],
            "event_id": event.id,
            "picks": [
                {"target": "KORD", "metric": "temp_high", "prediction": "Over"},
                {"target": "KSAW", "metric": "temp_low", "prediction": "Under", "captain": true},
            ]
        }),
        json!({
            "id": ids[1],
            "event_id": event.id,
            "expected_observations": [
                {"stations": "KORD", "temp_high": "Par", "wind_speed": "Par"}
            ],
            "captain": {"target": "KORD", "metric": "wind_speed"}
        }),
        json!({
            "id": ids[2],
            "event_id": event.id,
            "picks": [
                {"target": "KSAW", "metric": "wind_speed", "prediction": "Over", "captain": true},
                {"target": "KSAW", "metric": "temp_high", "prediction": "Par"},
            ]
        }),
    ];
    let (status, body) = test_app
        .submit_entries(event.id, json!({"event_id": event.id, "entries": entries}))
        .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));

    // Signed statement commits to scoring_rules = "showdown" and verifies.
    let loaded = fetch(&test_app, event.id).await;
    let signed_stmt = loaded.statement.as_ref().expect("statement signed");
    let oracle::statement::Terms::Observation(terms) = &signed_stmt.statement.terms else {
        panic!("expected observation terms");
    };
    assert_eq!(terms.scoring_rules, ScoringRules::Showdown);
    assert!(loaded.entries[1].picks[1].captain);

    test_app
        .clock
        .set(event.start_observation_date + Duration::hours(1));
    test_app.run_etl().await;
    let running = fetch(&test_app, event.id).await;
    let base_scores: Vec<Option<i64>> = running.entries.iter().map(|e| e.base_score).collect();
    assert_eq!(base_scores, vec![Some(331), Some(300), Some(343)]);

    test_app.clock.set(event.signing_date);
    test_app.run_etl().await;
    let signed = fetch(&test_app, event.id).await;
    assert_eq!(signed.status, EventStatus::Signed);
    // Entry 2 (34.3 pts) beats Entry 0 (33.1 pts) cleanly with no tie!
    assert_attests(&test_app, &signed, &[2]);
}

/// The first entry loses its Captain and two ordinary picks with one station.
/// Its six perfect surviving picks beat the second entry's higher raw total.
#[tokio::test]
async fn adjusted_showdown_attests_the_winner_by_surviving_points() {
    use oracle::scoring::ScoringRules;
    let locations = ["KORD", "KSAW", "KJXN", "KARB", "KMTO"];
    let metrics = ["temp_high", "temp_low", "wind_speed"];
    let mut weather = MockWeatherAccess::new();
    set_forecasts(&mut weather, |request, stations| {
        let values = stations
            .iter()
            .map(|s| (s.as_str(), 70, 50, 10))
            .collect::<Vec<_>>();
        Ok(forecasts_in_window(request, &values))
    });
    set_observations(&mut weather, |_, stations| {
        Ok(stations
            .iter()
            .filter(|s| s.as_str() != "KORD")
            .map(|s| observation(s, 70.0, 50.0, 10))
            .collect())
    });
    let app = spawn_app(Arc::new(weather)).await;
    let now = app.clock.now();
    let fits = metrics
        .iter()
        .map(|m| fitted_line(now, "", m, -1.5, 1.5))
        .collect();
    app.state
        .database
        .replace_line_fits("noaa_weather", 24, fits)
        .await
        .unwrap();
    let create = oracle::CreateEvent {
        locations: locations.map(String::from).to_vec(),
        total_allowed_entries: 2,
        number_of_values_per_entry: 9,
        scoring_rules: Some(ScoringRules::ShowdownAdjusted),
        ..event_at(now)
    };
    let (status, body) = app.create_event(&create).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let event: Event = serde_json::from_slice(&body).unwrap();
    let entries = [0, 1].map(|start| {
        let mut picks = Vec::new();
        for station in &locations[start..start + 3] {
            for metric in metrics {
                picks.push(pick(station, metric, "Par"));
            }
        }
        picks[0]["captain"] = json!(true);
        if start == 1 {
            picks[1]["prediction"] = json!("Over");
        }
        json!({"id": Uuid::now_v7(), "event_id": event.id, "picks": picks})
    });
    let (status, body) = app
        .submit_entries(event.id, json!({"event_id": event.id, "entries": entries}))
        .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    app.clock.set(event.signing_date);
    app.run_etl().await;
    let signed = fetch(&app, event.id).await;
    assert_eq!(signed.status, EventStatus::Signed);
    assert_eq!(signed.entries[0].base_score, Some(378000));
    assert_eq!(signed.entries[1].base_score, Some(340200));
    assert_attests(&app, &signed, &[0]);
}

/// Adjusted Showdown accepts 3..=6 metrics (including precipitation metrics) and settles
/// through a single station outage even when an entry loses 4 picks on that station.
#[tokio::test]
async fn adjusted_showdown_with_precipitation_metrics_settles_through_one_station_outage() {
    use oracle::scoring::ScoringRules;
    let locations = ["KORD", "KSAW", "KJXN", "KARB", "KMTO"];
    let metrics = [
        "temp_high",
        "temp_low",
        "wind_speed",
        "precip_amt",
        "rain_amt",
    ];
    let mut weather = MockWeatherAccess::new();
    set_forecasts(&mut weather, |request, stations| {
        let values = stations
            .iter()
            .map(|s| (s.as_str(), 70, 50, 10))
            .collect::<Vec<_>>();
        let mut rows = forecasts_in_window(request, &values);
        for row in &mut rows {
            row.precip_amt = Some(0.20);
            row.rain_amt = Some(0.20);
        }
        Ok(rows)
    });
    set_observations(&mut weather, |_, stations| {
        Ok(stations
            .iter()
            .filter(|s| s.as_str() != "KORD")
            .map(|s| {
                let mut obs = observation(s, 70.0, 50.0, 10);
                obs.precip_amt = Some(0.40);
                obs.rain_amt = Some(0.40);
                obs
            })
            .collect())
    });
    let app = spawn_app(Arc::new(weather)).await;
    let now = app.clock.now();
    let fits = metrics
        .iter()
        .map(|m| fitted_line(now, "", m, -1.5, 1.5))
        .collect();
    app.state
        .database
        .replace_line_fits("noaa_weather", 24, fits)
        .await
        .unwrap();

    // 2 metrics and 7 metrics are rejected for adjusted Showdown.
    let too_few = oracle::CreateEvent {
        locations: locations.map(String::from).to_vec(),
        scoring_fields: Some(vec!["temp_high".into(), "temp_low".into()]),
        total_allowed_entries: 2,
        number_of_values_per_entry: 9,
        scoring_rules: Some(ScoringRules::ShowdownAdjusted),
        ..event_at(now)
    };
    let (status, _) = app.create_event(&too_few).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let mut base = event_at(now);
    let tomorrow_06z = (now + time::Duration::days(1))
        .replace_hour(6)
        .unwrap()
        .replace_minute(0)
        .unwrap()
        .replace_second(0)
        .unwrap()
        .replace_nanosecond(0)
        .unwrap();
    base.start_observation_date = tomorrow_06z;
    base.end_observation_date = tomorrow_06z + time::Duration::days(1);
    base.signing_date = base.end_observation_date + time::Duration::hours(2);
    let create = oracle::CreateEvent {
        locations: locations.map(String::from).to_vec(),
        scoring_fields: Some(metrics.map(String::from).to_vec()),
        total_allowed_entries: 2,
        number_of_values_per_entry: 9,
        scoring_rules: Some(ScoringRules::ShowdownAdjusted),
        ..base
    };
    let (status, body) = app.create_event(&create).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let event: Event = serde_json::from_slice(&body).unwrap();

    // Entry 0 puts 4 picks on KORD (including captain), leaving 5 surviving picks.
    let mut e0_picks = vec![
        pick("KORD", "temp_high", "Par"),
        pick("KORD", "temp_low", "Par"),
        pick("KORD", "wind_speed", "Par"),
        pick("KORD", "precip_amt", "Par"),
        pick("KSAW", "temp_high", "Par"),
        pick("KSAW", "temp_low", "Par"),
        pick("KSAW", "wind_speed", "Par"),
        pick("KSAW", "precip_amt", "Par"),
        pick("KSAW", "rain_amt", "Par"),
    ];
    e0_picks[0]["captain"] = json!(true);

    // Entry 1 has all 9 picks on surviving stations, with one miss on KJXN/temp_high.
    let mut e1_picks = vec![
        pick("KSAW", "temp_high", "Par"),
        pick("KSAW", "temp_low", "Par"),
        pick("KSAW", "wind_speed", "Par"),
        pick("KSAW", "precip_amt", "Par"),
        pick("KSAW", "rain_amt", "Par"),
        pick("KJXN", "temp_high", "Over"),
        pick("KJXN", "temp_low", "Par"),
        pick("KJXN", "wind_speed", "Par"),
        pick("KJXN", "precip_amt", "Par"),
    ];
    e1_picks[0]["captain"] = json!(true);

    let entries = [
        json!({"id": Uuid::now_v7(), "event_id": event.id, "picks": e0_picks}),
        json!({"id": Uuid::now_v7(), "event_id": event.id, "picks": e1_picks}),
    ];
    let (status, body) = app
        .submit_entries(event.id, json!({"event_id": event.id, "entries": entries}))
        .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    app.clock.set(event.signing_date);
    app.run_etl().await;
    let signed = fetch(&app, event.id).await;
    assert_eq!(signed.status, EventStatus::Signed);
    assert_eq!(signed.entries[0].base_score, Some(378000));
    assert_eq!(signed.entries[1].base_score, Some(340200));
    assert_attests(&app, &signed, &[0]);
}

/// When two stations in an adjusted Showdown fail solely due to observation
/// coverage, the settlement block names both stations and counts under
/// `oracle_events_blocked_on_source_coverage` instead of aging the attestable
/// gauge (`OracleAttestationOverdue`).
#[tokio::test]
async fn adjusted_showdown_coverage_block_names_stations_and_counts_as_source_coverage() {
    use oracle::scoring::ScoringRules;
    let locations = ["KORD", "KSAW", "KJXN", "KARB", "KMTO"];
    let metrics = ["temp_high", "temp_low", "wind_speed"];
    let mut weather = MockWeatherAccess::new();
    set_forecasts(&mut weather, |request, stations| {
        let values = stations
            .iter()
            .map(|s| (s.as_str(), 70, 50, 10))
            .collect::<Vec<_>>();
        Ok(forecasts_in_window(request, &values))
    });
    set_observations(&mut weather, |_, stations| {
        let missing: Vec<String> = stations
            .iter()
            .filter(|s| matches!(s.as_str(), "KORD" | "KSAW"))
            .cloned()
            .collect();
        if !missing.is_empty() {
            return Err(oracle::weather_data::Error::ObservationCoverage {
                stations: missing,
                reason: "usable reports have a gap longer than 90 minutes".into(),
            });
        }
        Ok(stations
            .iter()
            .map(|s| observation(s, 70.0, 50.0, 10))
            .collect())
    });
    let app = spawn_app(Arc::new(weather)).await;
    let now = app.clock.now();
    let fits = metrics
        .iter()
        .map(|m| fitted_line(now, "", m, -1.5, 1.5))
        .collect();
    app.state
        .database
        .replace_line_fits("noaa_weather", 24, fits)
        .await
        .unwrap();
    let create = oracle::CreateEvent {
        locations: locations.map(String::from).to_vec(),
        total_allowed_entries: 2,
        number_of_values_per_entry: 9,
        scoring_rules: Some(ScoringRules::ShowdownAdjusted),
        ..event_at(now)
    };
    let (status, body) = app.create_event(&create).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let event: Event = serde_json::from_slice(&body).unwrap();
    let entries = [0, 1].map(|start| {
        let mut picks = Vec::new();
        for station in &locations[start..start + 3] {
            for metric in metrics {
                picks.push(pick(station, metric, "Par"));
            }
        }
        picks[0]["captain"] = json!(true);
        json!({"id": Uuid::now_v7(), "event_id": event.id, "picks": picks})
    });
    let (status, body) = app
        .submit_entries(event.id, json!({"event_id": event.id, "entries": entries}))
        .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));

    app.clock.set(event.signing_date + Duration::seconds(60));
    app.run_etl().await;

    let blocked = fetch(&app, event.id).await;
    assert!(blocked.attestation.is_none());
    let block = blocked.settlement_block.expect("settlement block recorded");
    assert_eq!(block.code, "source_unavailable");
    assert!(block.message.contains("KORD"), "{}", block.message);
    assert!(block.message.contains("KSAW"), "{}", block.message);
    assert!(
        block
            .message
            .contains("usable reports have a gap longer than 90 minutes"),
        "{}",
        block.message
    );
    assert!(!block.message.contains("KJXN"), "{}", block.message);

    let text = app.metrics().await;
    assert_eq!(metric(&text, "oracle_events_awaiting_attestation"), 1);
    assert_eq!(metric(&text, "oracle_events_blocked_on_source_coverage"), 1);
    assert_eq!(
        metric(
            &text,
            "oracle_oldest_event_awaiting_attestation_age_seconds"
        ),
        60
    );
    assert_eq!(
        metric(&text, "oracle_oldest_attestable_event_age_seconds"),
        0
    );
}

/// When two stations in an adjusted Showdown lack forecast baselines at
/// settlement, the event is recorded as `baseline_unavailable`, increments
/// both `oracle_events_blocked_on_source_coverage` and
/// `oracle_events_unsettleable`, and leaves
/// `oracle_oldest_attestable_event_age_seconds` at zero.
#[tokio::test]
async fn adjusted_showdown_two_missing_baselines_are_unsettleable_and_not_attestable() {
    use oracle::scoring::ScoringRules;
    let locations = ["KORD", "KSAW", "KJXN", "KARB", "KMTO"];
    let metrics = ["temp_high", "temp_low", "wind_speed"];
    let drop_baselines = Arc::new(AtomicBool::new(false));
    let drop = drop_baselines.clone();
    let mut weather = MockWeatherAccess::new();
    set_forecasts(&mut weather, move |request, stations| {
        let values = stations
            .iter()
            .map(|s| (s.as_str(), 70, 50, 10))
            .collect::<Vec<_>>();
        let mut rows = forecasts_in_window(request, &values);
        if drop.load(Ordering::SeqCst) {
            for row in &mut rows {
                if matches!(row.station_id.as_str(), "KORD" | "KSAW") {
                    row.wind_speed = None;
                }
            }
        }
        Ok(rows)
    });
    set_observations(&mut weather, |_, stations| {
        Ok(stations
            .iter()
            .map(|s| observation(s, 70.0, 50.0, 10))
            .collect())
    });
    let app = spawn_app(Arc::new(weather)).await;
    let now = app.clock.now();
    let fits = metrics
        .iter()
        .map(|m| fitted_line(now, "", m, -1.5, 1.5))
        .collect();
    app.state
        .database
        .replace_line_fits("noaa_weather", 24, fits)
        .await
        .unwrap();
    let create = oracle::CreateEvent {
        locations: locations.map(String::from).to_vec(),
        total_allowed_entries: 2,
        number_of_values_per_entry: 9,
        scoring_rules: Some(ScoringRules::ShowdownAdjusted),
        ..event_at(now)
    };
    let (status, body) = app.create_event(&create).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let event: Event = serde_json::from_slice(&body).unwrap();
    let entries = [0, 1].map(|start| {
        let mut picks = Vec::new();
        for station in &locations[start..start + 3] {
            for metric in metrics {
                picks.push(pick(station, metric, "Par"));
            }
        }
        picks[0]["captain"] = json!(true);
        json!({"id": Uuid::now_v7(), "event_id": event.id, "picks": picks})
    });
    let (status, body) = app
        .submit_entries(event.id, json!({"event_id": event.id, "entries": entries}))
        .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));

    drop_baselines.store(true, Ordering::SeqCst);
    app.clock.set(event.signing_date + Duration::seconds(60));
    app.run_etl().await;

    let blocked = fetch(&app, event.id).await;
    assert!(blocked.attestation.is_none());
    let block = blocked.settlement_block.expect("settlement block recorded");
    assert_eq!(block.code, "baseline_unavailable");
    assert!(block.message.contains("KORD"), "{}", block.message);
    assert!(block.message.contains("KSAW"), "{}", block.message);
    assert!(!block.message.contains("KJXN"), "{}", block.message);

    let text = app.metrics().await;
    assert_eq!(metric(&text, "oracle_events_awaiting_attestation"), 1);
    assert_eq!(metric(&text, "oracle_events_blocked_on_source_coverage"), 1);
    assert_eq!(metric(&text, "oracle_events_unsettleable"), 1);
    assert_eq!(
        metric(
            &text,
            "oracle_oldest_event_awaiting_attestation_age_seconds"
        ),
        60
    );
    assert_eq!(
        metric(&text, "oracle_oldest_attestable_event_age_seconds"),
        0
    );
}

/// Without a fitted line, and no pooled one, a `lines` event is refused
/// rather than scored some other way.
#[tokio::test]
async fn lines_events_need_a_line_for_every_pick() {
    use oracle::{CreateEvent, scoring::ScoringRules};
    let test_app = app_with_weather().await;
    let now = test_app.clock.now();
    test_app
        .state
        .database
        .replace_line_fits(
            "noaa_weather",
            24,
            vec![fitted_line(now, "", "temp_high", -1.5, 1.5)],
        )
        .await
        .unwrap();
    let create = CreateEvent {
        scoring_rules: Some(ScoringRules::Lines),
        ..event_at(now)
    };
    let (status, body) = test_app.create_event(&create).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let body = String::from_utf8_lossy(&body);
    assert!(body.contains("KORD/temp_low"), "{body}");
    assert!(!body.contains("temp_high"), "{body}");

    let current: Value = test_app
        .get_json("/oracle/lines?targets=KORD&metrics=temp_high,wind_speed")
        .await;
    assert_eq!(current["missing"], json!(["KORD/wind_speed"]));

    // Events that do not ask for lines keep the fixed rules.
    let (status, body) = test_app.create_event(&event_at(now)).await;
    assert_eq!(status, StatusCode::OK);
    let event: Event = serde_json::from_slice(&body).unwrap();
    assert_eq!(event.scoring_rules, ScoringRules::Fixed);
    assert!(event.lines.is_empty());
}

/// Full multi-round Streak / Survivor lifecycle:
/// - Creates a 4-week 1-strike Avoid-Tail event.
/// - Registers 3 entries without upfront picks and verifies the signed `Terms::Streak` statement.
/// - Round 1: Entry 0 & Entry 1 win; Entry 2 loses and is eliminated.
/// - Round 2: Entry 0 picks & wins; Entry 1 forgets to pick (eliminated via MissedPick).
/// - Sole survivor (Entry 0) triggers immediate early attestation weeks before `signing_date`.
#[tokio::test]
async fn streak_event_lifecycle_weekly_picks_missed_pick_and_early_attestation() {
    use crate::helpers::signed;
    use axum::http::Method;
    use oracle::{
        CreateEvent, EventRoundsResponse, StreakConfig, StreakEliminationReason, StreakPickMode,
        StreakPickOutcome, StreakPrediction, scoring::ScoringRules,
    };

    let test_app = app_with_weather().await;
    let now = test_app.clock.now();
    test_app
        .state
        .database
        .replace_line_fits(
            "noaa_weather",
            24,
            vec![
                fitted_line(now, "KORD", "temp_high", -1.5, 1.5),
                fitted_line(now, "KSAW", "temp_high", -2.5, 0.5),
                fitted_line(now, "", "temp_high", -2.0, 2.0),
                fitted_line(now, "", "temp_low", -1.5, 1.5),
                fitted_line(now, "", "wind_speed", -1.5, 1.5),
            ],
        )
        .await
        .unwrap();

    let start = now + Duration::hours(1);
    let round_interval = 7 * 86_400u64;
    let total_rounds = 4u32;
    let end = start + Duration::seconds((total_rounds as i64) * (round_interval as i64));
    let create = CreateEvent {
        id: Uuid::now_v7(),
        source: None,
        start_observation_date: start,
        end_observation_date: end,
        signing_date: end + Duration::hours(3),
        locations: vec!["KORD".into(), "KSAW".into()],
        number_of_values_per_entry: 1,
        total_allowed_entries: 3,
        number_of_places_win: 1,
        scoring_fields: None,
        unlisted: false,
        scoring_rules: Some(ScoringRules::Streak),
        lines_from_event: None,
        streak: Some(StreakConfig {
            total_rounds,
            round_interval_secs: round_interval,
            observation_window_secs: 86_400,
            strikes_allowed: 1,
            pick_mode: StreakPickMode::AvoidTail,
        }),
    };
    let (status, body) = test_app.create_event(&create).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let event: Event = serde_json::from_slice(&body).unwrap();
    assert_eq!(event.scoring_rules, ScoringRules::Streak);
    assert_eq!(event.streak.unwrap().total_rounds, 4);

    // Register two opening picks and a legacy entry without a pick.
    let ids: Vec<Uuid> = (0..3).map(|_| Uuid::now_v7()).collect();
    let entries: Vec<Value> = ids
        .iter()
        .map(|id| json!({"id": id, "event_id": event.id}))
        .collect();
    let first = json!({"entry_id": ids[0], "target": "KORD", "metric": "temp_high", "prediction": "not_over"});
    let second = json!({"entry_id": ids[1], "target": "KSAW", "metric": "wind_speed", "prediction": "not_under"});
    let roster =
        |picks: Value| json!({"event_id":event.id, "entries":entries, "opening_picks":picks});
    for invalid in [
        json!([first, first]),
        json!([first,{"entry_id":Uuid::now_v7(),"target":"KORD","metric":"temp_high","prediction":"not_under"}]),
        json!([first,{"entry_id":ids[1],"target":"BAD","metric":"temp_high","prediction":"not_over"}]),
    ] {
        let (status, _) = test_app.submit_entries(event.id, roster(invalid)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
    // A delayed roster must not seed picks at or after the first lock.
    test_app.clock.set(start + Duration::days(6));
    let (status, _) = test_app
        .submit_entries(event.id, roster(json!([first])))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    test_app.clock.set(now);
    let (status, body) = test_app
        .submit_entries(event.id, roster(json!([first, second])))
        .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));

    let path = format!("/oracle/events/{}/rounds", event.id);
    let public: EventRoundsResponse = test_app.get_json(&path).await;
    assert!(public.rounds[0].picks.is_empty());
    assert!(!public.rounds[0].lines.is_empty());
    let (status, other) = test_app
        .send(signed(
            Method::GET,
            &path,
            vec![],
            &test_app.other_coordinator,
        ))
        .await;
    assert_eq!(status, StatusCode::OK);
    let other: EventRoundsResponse = serde_json::from_slice(&other).unwrap();
    assert!(other.rounds[0].picks.is_empty());
    let (status, body) = test_app
        .send(signed(Method::GET, &path, vec![], &test_app.coordinator))
        .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let private: EventRoundsResponse = serde_json::from_slice(&body).unwrap();
    assert_eq!(private.rounds[0].picks.len(), 2);
    assert!(
        private.rounds[0]
            .picks
            .iter()
            .any(|p| p.entry_id == ids[0] && p.prediction == StreakPrediction::NotOver)
    );

    // Signed statement commits to `Terms::Streak`.
    let loaded = fetch(&test_app, event.id).await;
    let signed_stmt = loaded.statement.as_ref().expect("statement signed");
    let oracle::statement::Terms::Streak(terms) = &signed_stmt.statement.terms else {
        panic!("expected streak terms");
    };
    assert_eq!(terms.total_rounds, 4);
    assert_eq!(terms.strikes_allowed, 1);

    // Move into Round 1 pick window (between open_at and obs_start).
    test_app.clock.set(start + Duration::hours(2));
    let rounds: EventRoundsResponse = test_app
        .get_json(&format!("/oracle/events/{}/rounds", event.id))
        .await;
    assert_eq!(rounds.current_round, Some(1));
    assert_eq!(rounds.rounds.len(), 4);
    assert!(!rounds.rounds[0].lines.is_empty());

    assert!(rounds.rounds[0].picks.is_empty());
    // Edit the first pick, keep the second and submit the legacy entry’s first pick.
    // Entry 0: KORD temp_high NotUnder -> WIN (+50 margin)
    // Entry 1: KSAW wind_speed NotUnder (miss = +3, band [-1.5, 1.5]) -> WIN (+38 margin)
    // Entry 2: KORD temp_high NotOver (miss = +5 > 1.5) -> LOSS (eliminated!)
    for (entry_id, target, metric, pred) in [
        (ids[0], "KORD", "temp_high", StreakPrediction::NotUnder),
        (ids[2], "KORD", "temp_high", StreakPrediction::NotOver),
    ] {
        let pick_body = serde_json::to_vec(&json!({
            "entry_id": entry_id,
            "target": target,
            "metric": metric,
            "prediction": pred,
        }))
        .unwrap();
        let path = format!("/oracle/events/{}/rounds/1/picks", event.id);
        let (status, resp) = test_app
            .send(signed(
                Method::POST,
                &path,
                pick_body,
                &test_app.coordinator,
            ))
            .await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&resp));
    }

    // Advance past Round 1 settlement delay (end + 2h) and settle Round 1.
    let r1_end = rounds.rounds[0].end_observation_date;
    test_app.clock.set(r1_end + Duration::hours(2));
    test_app.run_etl().await;

    let after_r1: EventRoundsResponse = test_app
        .get_json(&format!("/oracle/events/{}/rounds", event.id))
        .await;
    assert_eq!(after_r1.current_round, Some(2));
    assert_eq!(after_r1.rounds[0].picks[0].outcome, StreakPickOutcome::Win);
    assert_eq!(after_r1.rounds[0].picks[1].outcome, StreakPickOutcome::Win);
    assert_eq!(after_r1.rounds[0].picks[2].outcome, StreakPickOutcome::Loss);
    let s2 = after_r1
        .standings
        .iter()
        .find(|s| s.entry_id == ids[2])
        .unwrap();
    assert!(!s2.alive);
    assert_eq!(s2.eliminated_round, Some(1));
    assert_eq!(s2.elimination_reason, Some(StreakEliminationReason::Loss));

    // Eliminated Entry 2 cannot submit a Round 2 pick.
    let path_r2 = format!("/oracle/events/{}/rounds/2/picks", event.id);
    let (status, _) = test_app
        .send(signed(
            Method::POST,
            &path_r2,
            serde_json::to_vec(&json!({
                "entry_id": ids[2],
                "target": "KORD",
                "metric": "temp_high",
                "prediction": StreakPrediction::NotUnder,
            }))
            .unwrap(),
            &test_app.coordinator,
        ))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Round 2: Entry 0 picks & wins; Entry 1 forgets to pick (MissedPick -> eliminated).
    let (status, resp) = test_app
        .send(signed(
            Method::POST,
            &path_r2,
            serde_json::to_vec(&json!({
                "entry_id": ids[0],
                "target": "KORD",
                "metric": "temp_high",
                "prediction": StreakPrediction::NotUnder,
            }))
            .unwrap(),
            &test_app.coordinator,
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&resp));

    // Advance past Round 2 settlement delay (still 2 weeks before signing_date!).
    let r2_end = after_r1.rounds[1].end_observation_date;
    test_app.clock.set(r2_end + Duration::hours(2));
    test_app.run_etl().await;

    // Early attestation: Entry 0 is sole survivor and wins immediately!
    let finished = fetch(&test_app, event.id).await;
    assert_eq!(finished.status, EventStatus::Signed);
    assert_attests(&test_app, &finished, &[0]);

    let final_rounds: EventRoundsResponse = test_app
        .get_json(&format!("/oracle/events/{}/rounds", event.id))
        .await;
    assert_eq!(final_rounds.current_round, None);
    let s1 = final_rounds
        .standings
        .iter()
        .find(|s| s.entry_id == ids[1])
        .unwrap();
    assert!(!s1.alive);
    assert_eq!(s1.eliminated_round, Some(2));
    assert_eq!(
        s1.elimination_reason,
        Some(StreakEliminationReason::MissedPick)
    );
}
