//! Read-only planning evidence. A compatible forecast does not promise future
//! observations, collector uptime, station capability, or a settlement outcome.
//!
//! An assessment reads a week of published forecast files, seconds of work
//! and up to a gigabyte, so assessments are kept per question until new
//! data arrives (at most 10 minutes) and built on a heavy turn (see
//! [`crate::heavy`]).

use axum::{
    Json,
    extract::{Query, State},
};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, sync::Arc};
use time::{Duration, OffsetDateTime, UtcOffset};
use utoipa::{IntoParams, ToSchema};

use crate::{
    AppError, AppState,
    heavy::Turns,
    routes::{Audience, ForecastRequest, TemperatureUnit, stations::PUBLIC_FORECAST_HISTORY},
    sources::noaa::{
        HUMIDITY, MIX_AMT, PRECIP_AMT, PRECIP_PHASE, RAIN_AMT, SNOW_AMT, TEMP_HIGH, TEMP_LOW,
        WIND_DIRECTION, WIND_SPEED,
    },
    weather_data::{ForecastAssessment, ForecastNativeInterval, validate_station_id},
};

const MAX_STATIONS: usize = 20;
const MAX_WINDOW: Duration = Duration::days(7);
const METRICS: [&str; 10] = [
    TEMP_HIGH,
    TEMP_LOW,
    WIND_SPEED,
    WIND_DIRECTION,
    RAIN_AMT,
    SNOW_AMT,
    HUMIDITY,
    PRECIP_AMT,
    MIX_AMT,
    PRECIP_PHASE,
];

#[derive(Debug, Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
pub struct WindowCompatibilityRequest {
    #[serde(with = "time::serde::rfc3339")]
    pub start: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub end: OffsetDateTime,
    /// Between 1 and 20 distinct station IDs, separated by commas.
    pub station_ids: String,
    /// Metric IDs separated by commas. Defaults to temp_high,temp_low,wind_speed.
    pub metrics: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct RequestedWindow {
    #[serde(with = "time::serde::rfc3339")]
    pub start: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub end: OffsetDateTime,
    pub station_ids: Vec<String>,
    pub metrics: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct MetricCompatibility {
    pub station_id: String,
    pub metric: String,
    pub unit: String,
    pub baseline_available: bool,
    pub baseline: Option<f64>,
    pub reason: Option<String>,
    pub native_intervals: Vec<ForecastNativeInterval>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ObservationPlanningStatus {
    /// The requested window has not ended; future measurements do not exist yet.
    Pending,
    /// This endpoint checks forecasts, not observation quality or completeness.
    NotAssessed,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PrecipitationCapability {
    /// Recent verified reports exist. Future service is not guaranteed.
    RecentlyObserved,
    /// No verified recent evidence was available. This does not mean unsupported.
    #[default]
    Unknown,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct StationCapability {
    pub station_id: String,
    pub fixed_hour_precipitation_source: PrecipitationCapability,
    #[serde(default)]
    pub mrms_precipitation_source: PrecipitationCapability,
    #[serde(default)]
    pub climate_snow_source: PrecipitationCapability,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct WindowCompatibility {
    pub source: String,
    pub requested_window: RequestedWindow,
    #[serde(with = "time::serde::rfc3339")]
    pub evaluated_at: OffsetDateTime,
    pub forecasts: Vec<MetricCompatibility>,
    pub observations: ObservationPlanningStatus,
    pub stations: Vec<StationCapability>,
    /// Always false: planning evidence never authorizes a signature.
    pub settlement_ready: bool,
    /// Present when the optional recent precipitation capability lookup failed.
    pub precipitation_capability_warning: Option<String>,
    pub notice: String,
}

fn invalid(message: impl Into<String>) -> AppError {
    AppError::InvalidRequest(message.into())
}

/// One planning question: a window in UTC, its stations and metrics in the
/// order asked, as the answer lists them.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PlanKey {
    start: OffsetDateTime,
    end: OffsetDateTime,
    stations: Vec<String>,
    metrics: Vec<String>,
}

impl PlanKey {
    /// Retained bytes of a kept assessment, roughly.
    pub(crate) fn estimated_bytes(&self, plan: &Arc<WindowCompatibility>) -> usize {
        let strings = |values: &[String]| {
            std::mem::size_of_val(values) + values.iter().map(String::capacity).sum::<usize>()
        };
        std::mem::size_of::<Self>()
            + std::mem::size_of::<WindowCompatibility>()
            + 2 * (strings(&self.stations) + strings(&self.metrics))
            + plan.forecasts.capacity() * (std::mem::size_of::<MetricCompatibility>() + 256)
            + plan.stations.capacity() * (std::mem::size_of::<StationCapability>() + 16)
            + plan.notice.capacity()
    }
}

/// Whether observations of a window ending at `end` can exist at `now`.
fn observation_status(end: OffsetDateTime, now: OffsetDateTime) -> ObservationPlanningStatus {
    if end > now {
        ObservationPlanningStatus::Pending
    } else {
        ObservationPlanningStatus::NotAssessed
    }
}

impl WindowCompatibilityRequest {
    fn checked(&self) -> Result<(Vec<String>, Vec<String>), AppError> {
        if self.start >= self.end || self.end - self.start > MAX_WINDOW {
            return Err(invalid(
                "start must precede end and the requested window must be at most 7 days",
            ));
        }
        let stations = self
            .station_ids
            .split(',')
            .map(str::trim)
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if stations.is_empty()
            || stations.len() > MAX_STATIONS
            || stations.iter().collect::<HashSet<_>>().len() != stations.len()
        {
            return Err(invalid(
                "station_ids must list between 1 and 20 distinct stations",
            ));
        }
        for station in &stations {
            validate_station_id(station)?;
        }
        let metrics = self
            .metrics
            .as_deref()
            .unwrap_or("temp_high,temp_low,wind_speed")
            .split(',')
            .map(str::trim)
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if metrics.is_empty()
            || metrics.len() > METRICS.len()
            || metrics.iter().collect::<HashSet<_>>().len() != metrics.len()
            || metrics
                .iter()
                .any(|metric| !METRICS.contains(&metric.as_str()))
        {
            return Err(invalid(
                "metrics must be distinct NOAA metric IDs: temp_high,temp_low,wind_speed,wind_direction,rain_amt,snow_amt,humidity,precip_amt,mix_amt,precip_phase",
            ));
        }
        Ok((stations, metrics))
    }
}

fn metric_compatibility(
    station: &str,
    metric: &str,
    rows: &[ForecastAssessment],
) -> MetricCompatibility {
    let mut matching = rows
        .iter()
        .filter(|row| row.station_id == station && row.metric == metric);
    let row = matching.next();
    let ambiguous = matching.next().is_some();
    let (baseline, reason, native_intervals) = match row {
        Some(row) if !ambiguous => {
            let baseline = row
                .value
                .filter(|value| value.is_finite() && row.reason.is_none());
            let reason =
                if baseline.is_some() {
                    None
                } else {
                    Some(row.reason.clone().unwrap_or_else(|| {
                        "No verified baseline covers this metric and window".into()
                    }))
                };
            (baseline, reason, row.native_intervals.clone())
        }
        _ => (
            None,
            Some(
                "A unique forecast assessment was not available for this station and metric".into(),
            ),
            vec![],
        ),
    };
    let unit = match metric {
        TEMP_HIGH | TEMP_LOW => "fahrenheit",
        WIND_SPEED => "knots",
        WIND_DIRECTION => "degrees_true",
        HUMIDITY => "percent",
        PRECIP_PHASE => "category",
        _ => "inches",
    };
    MetricCompatibility {
        station_id: station.into(),
        metric: metric.into(),
        unit: unit.into(),
        baseline_available: baseline.is_some(),
        baseline,
        reason,
        native_intervals,
    }
}

#[utoipa::path(
    get,
    path = "/stations/window-compatibility",
    params(WindowCompatibilityRequest),
    responses(
        (status = OK, description = "Read-only forecast window assessment; never settlement authorization", body = WindowCompatibility),
        (status = BAD_REQUEST, description = "Invalid station, metric, or bounded time window"),
        (status = SERVICE_UNAVAILABLE, description = "Forecast quality could not be assessed"),
        (status = INTERNAL_SERVER_ERROR, description = "Forecast source could not be read")
    )
)]
pub async fn window_compatibility(
    audience: Audience,
    State(state): State<Arc<AppState>>,
    Query(request): Query<WindowCompatibilityRequest>,
) -> Result<Json<WindowCompatibility>, AppError> {
    let (stations, metrics) = request.checked()?;
    let now = state.oracle.now();
    let start_utc = request.start.to_offset(UtcOffset::UTC);
    let end_utc = request.end.to_offset(UtcOffset::UTC);
    if audience == Audience::Public {
        let issued_end = now.min(start_utc.saturating_sub(Duration::nanoseconds(1)));
        if issued_end < now - PUBLIC_FORECAST_HISTORY {
            return Err(invalid(format!(
                "window-compatibility covers forecasts from the last {} days only; older archives are listed at /files",
                PUBLIC_FORECAST_HISTORY.whole_days()
            )));
        }
    }
    // Canonicalize the cache key (whole-second timestamps and sorted lists)
    // so nanosecond or parameter-order variations cannot bust the cache.
    let mut key_stations = stations.clone();
    key_stations.sort_unstable();
    let mut key_metrics = metrics.clone();
    key_metrics.sort_unstable();
    let key = PlanKey {
        start: start_utc.replace_nanosecond(0).unwrap_or(start_utc),
        end: end_utc.replace_nanosecond(0).unwrap_or(end_utc),
        stations: key_stations,
        metrics: key_metrics,
    };
    let generation = state.data_generation();
    let builder = state.clone();
    let assess_key = PlanKey {
        start: start_utc,
        end: end_utc,
        stations: stations.clone(),
        metrics: metrics.clone(),
    };
    let plan = state
        .plans()
        .get(
            state.heavy(),
            Turns::One,
            key,
            generation,
            move || async move { assess(&builder, assess_key).await.map(Arc::new) },
        )
        .await
        .map_err(|error| state.turned_away(error))?;
    // Kept assessments say when they were made; whether observations can
    // exist yet depends on the time asked. Reorder to match the caller's request.
    let mut plan = plan.as_ref().clone();
    plan.observations = observation_status(end_utc, state.oracle.now());
    plan.requested_window = RequestedWindow {
        start: start_utc,
        end: end_utc,
        station_ids: stations.clone(),
        metrics: metrics.clone(),
    };
    let forecast_by_pair: std::collections::HashMap<(String, String), MetricCompatibility> = plan
        .forecasts
        .into_iter()
        .map(|item| ((item.station_id.clone(), item.metric.clone()), item))
        .collect();
    plan.forecasts = stations
        .iter()
        .flat_map(|station| {
            metrics.iter().filter_map(|metric| {
                forecast_by_pair
                    .get(&(station.clone(), metric.clone()))
                    .cloned()
            })
        })
        .collect();
    let station_by_id: std::collections::HashMap<String, StationCapability> = plan
        .stations
        .into_iter()
        .map(|item| (item.station_id.clone(), item))
        .collect();
    plan.stations = stations
        .iter()
        .filter_map(|station| station_by_id.get(station).cloned())
        .collect();
    Ok(Json(plan))
}

/// Assesses the window, stations and metrics of `key` now.
async fn assess(state: &AppState, key: PlanKey) -> Result<WindowCompatibility, AppError> {
    let PlanKey {
        start,
        end,
        stations,
        metrics,
    } = key;
    let now = state.oracle.now();
    let issued_end = now.min(start.saturating_sub(Duration::nanoseconds(1)));
    let forecast_request = ForecastRequest {
        start: Some(start),
        end: Some(end),
        generated_start: Some(issued_end.saturating_sub(MAX_WINDOW)),
        generated_end: Some(issued_end),
        station_ids: stations.join(","),
        temperature_unit: TemperatureUnit::Fahrenheit,
    };
    let (forecast, capabilities, mrms_caps, snow_caps) = tokio::join!(
        state
            .weather_db
            .forecast_assessment(&forecast_request, stations.clone()),
        state
            .weather_db
            .precipitation_station_capabilities(stations.clone()),
        state
            .weather_db
            .mrms_precipitation_station_capabilities(stations.clone()),
        state
            .weather_db
            .climate_snow_station_capabilities(stations.clone()),
    );
    let forecast = forecast?;
    let (capabilities, warning) = match capabilities {
        Ok(stations) => (stations, None),
        Err(error) => {
            log::warn!("window planning: precipitation capability lookup failed: {error:#}");
            (vec![], Some("Recent fixed-hour precipitation capability could not be checked; station support remains unknown".into()))
        }
    };
    let mrms_caps = mrms_caps.unwrap_or_default();
    let snow_caps = snow_caps.unwrap_or_default();
    Ok(WindowCompatibility {
        source: "noaa_weather".into(),
        forecasts: stations.iter().flat_map(|station| metrics.iter()
            .map(|metric| metric_compatibility(station, metric, &forecast))).collect(),
        observations: observation_status(end, now),
        stations: stations.iter().map(|station| StationCapability {
            station_id: station.clone(),
            fixed_hour_precipitation_source: if capabilities.contains(station) {
                PrecipitationCapability::RecentlyObserved
            } else { PrecipitationCapability::Unknown },
            mrms_precipitation_source: if mrms_caps.contains(station) {
                PrecipitationCapability::RecentlyObserved
            } else { PrecipitationCapability::Unknown },
            climate_snow_source: if snow_caps.contains(station) {
                PrecipitationCapability::RecentlyObserved
            } else { PrecipitationCapability::Unknown },
        }).collect(),
        requested_window: RequestedWindow { start, end, station_ids: stations, metrics },
        evaluated_at: now,
        settlement_ready: false,
        precipitation_capability_warning: warning,
        notice: "Forecast compatibility is provisional. Native boundaries do not guarantee future measurements. Settlement must verify the announced window, station coverage, reporting cadence, and every enabled metric again.".into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn station_id_strategy() -> impl Strategy<Value = String> {
        "[A-Z][A-Z0-9]{3}"
    }

    fn metric_strategy() -> impl Strategy<Value = &'static str> {
        prop_oneof![
            Just(TEMP_HIGH),
            Just(TEMP_LOW),
            Just(WIND_SPEED),
            Just(WIND_DIRECTION),
            Just(RAIN_AMT),
            Just(SNOW_AMT),
            Just(HUMIDITY),
        ]
    }

    proptest! {
        #[test]
        fn checked_accepts_valid_bounded_requests_and_preserves_order(
            start_ts in 1_704_067_200i64..=1_861_920_000i64,
            duration_secs in 1i64..=(7 * 86_400),
            stations in prop::collection::btree_set(station_id_strategy(), 1..=MAX_STATIONS),
            metrics_opt in prop::option::of(prop::collection::btree_set(metric_strategy(), 1..=METRICS.len())),
        ) {
            let start = OffsetDateTime::from_unix_timestamp(start_ts).unwrap();
            let end = start + Duration::seconds(duration_secs);
            let expected_stations: Vec<String> = stations.into_iter().collect();
            let expected_metrics: Vec<String> = match &metrics_opt {
                Some(set) => set.iter().map(|m| (*m).to_owned()).collect(),
                None => vec!["temp_high".into(), "temp_low".into(), "wind_speed".into()],
            };
            let req = WindowCompatibilityRequest {
                start,
                end,
                station_ids: expected_stations.join(", "),
                metrics: metrics_opt.map(|set| set.into_iter().collect::<Vec<_>>().join(" , ")),
            };

            let (got_stations, got_metrics) = req.checked().expect("valid request must pass checked()");
            prop_assert_eq!(got_stations, expected_stations);
            prop_assert_eq!(got_metrics, expected_metrics);
        }

        #[test]
        fn checked_rejects_invalid_windows_stations_and_metrics(
            start_ts in 1_704_067_200i64..=1_861_920_000i64,
            bad_duration in prop_oneof![-86_400i64..=0i64, (7i64 * 86_400 + 1)..=(30i64 * 86_400)],
            station in station_id_strategy(),
            metric in metric_strategy(),
        ) {
            let start = OffsetDateTime::from_unix_timestamp(start_ts).unwrap();
            let good_end = start + Duration::hours(24);

            // Invalid window (start >= end or > 7 days).
            let bad_window = WindowCompatibilityRequest {
                start,
                end: start + Duration::seconds(bad_duration),
                station_ids: station.clone(),
                metrics: None,
            };
            prop_assert!(matches!(bad_window.checked(), Err(AppError::InvalidRequest(_))));

            // Duplicate station.
            let dup_station = WindowCompatibilityRequest {
                start,
                end: good_end,
                station_ids: format!("{station},{station}"),
                metrics: None,
            };
            prop_assert!(matches!(dup_station.checked(), Err(AppError::InvalidRequest(_))));

            // Too many stations (> MAX_STATIONS).
            let too_many: Vec<String> = (0..=MAX_STATIONS).map(|i| format!("K{i:03}")).collect();
            let over_cap = WindowCompatibilityRequest {
                start,
                end: good_end,
                station_ids: too_many.join(","),
                metrics: None,
            };
            prop_assert!(matches!(over_cap.checked(), Err(AppError::InvalidRequest(_))));

            // Duplicate metric.
            let dup_metric = WindowCompatibilityRequest {
                start,
                end: good_end,
                station_ids: station.clone(),
                metrics: Some(format!("{metric},{metric}")),
            };
            prop_assert!(matches!(dup_metric.checked(), Err(AppError::InvalidRequest(_))));

            // Unknown metric.
            let bad_metric = WindowCompatibilityRequest {
                start,
                end: good_end,
                station_ids: station,
                metrics: Some("unknown_metric".into()),
            };
            prop_assert!(matches!(bad_metric.checked(), Err(AppError::InvalidRequest(_))));
        }

        #[test]
        fn metric_compatibility_invariants_across_unique_missing_ambiguous_and_non_finite(
            station in station_id_strategy(),
            metric in metric_strategy(),
            value in prop_oneof![
                Just(None),
                (-100.0f64..=200.0f64).prop_map(Some),
                Just(Some(f64::NAN)),
                Just(Some(f64::INFINITY)),
                Just(Some(f64::NEG_INFINITY)),
            ],
            reason in prop::option::of("[a-z ]{1,30}"),
            copies in 0usize..=3usize,
        ) {
            let interval = ForecastNativeInterval {
                metric: metric.into(),
                start: "2026-01-17T00:00:00Z".into(),
                end: Some("2026-01-17T12:00:00Z".into()),
            };
            let rows: Vec<ForecastAssessment> = (0..copies)
                .map(|_| ForecastAssessment {
                    station_id: station.clone(),
                    metric: metric.into(),
                    value,
                    reason: reason.clone(),
                    native_intervals: vec![interval.clone()],
                })
                .collect();

            let mc = metric_compatibility(&station, metric, &rows);
            prop_assert_eq!(mc.station_id, station);
            prop_assert_eq!(mc.metric, metric);
            prop_assert_eq!(mc.baseline_available, mc.baseline.is_some());
            prop_assert_ne!(mc.baseline_available, mc.reason.is_some());
            if let Some(b) = mc.baseline {
                prop_assert!(b.is_finite());
            }

            let expected_unit = match metric {
                TEMP_HIGH | TEMP_LOW => "fahrenheit",
                WIND_SPEED => "knots",
                WIND_DIRECTION => "degrees_true",
                HUMIDITY => "percent",
                _ => "inches",
            };
            prop_assert_eq!(mc.unit, expected_unit);

            let should_be_available = copies == 1
                && reason.is_none()
                && value.is_some_and(f64::is_finite);
            prop_assert_eq!(mc.baseline_available, should_be_available);
            if copies != 1 {
                prop_assert!(mc.native_intervals.is_empty());
            } else {
                prop_assert_eq!(mc.native_intervals, vec![interval]);
            }
        }
    }

    #[test]
    fn estimated_bytes_observation_status_and_exact_checked_boundaries() {
        let now = time::macros::datetime!(2026-09-28 12:00:00 UTC);
        assert!(matches!(
            observation_status(now, now),
            ObservationPlanningStatus::NotAssessed
        ));
        assert!(matches!(
            observation_status(now + Duration::SECOND, now),
            ObservationPlanningStatus::Pending
        ));

        let req = WindowCompatibilityRequest {
            start: now,
            end: now + MAX_WINDOW,
            station_ids: "KORD".into(),
            metrics: Some(METRICS.join(",")),
        };
        let (stations, metrics) = req.checked().unwrap();
        assert_eq!(stations, vec!["KORD"]);
        assert_eq!(metrics.len(), METRICS.len());

        let key = PlanKey {
            start: now,
            end: now + Duration::hours(6),
            stations: vec!["KORD".to_owned(), "KDEN".to_owned()],
            metrics: vec![
                "temp_high".to_owned(),
                "temp_low".to_owned(),
                "wind_speed".to_owned(),
            ],
        };
        let plan = Arc::new(WindowCompatibility {
            source: "noaa_weather".into(),
            requested_window: RequestedWindow {
                start: now,
                end: now + Duration::hours(6),
                station_ids: key.stations.clone(),
                metrics: key.metrics.clone(),
            },
            evaluated_at: now,
            forecasts: Vec::with_capacity(3),
            observations: ObservationPlanningStatus::Pending,
            stations: Vec::with_capacity(4),
            settlement_ready: false,
            precipitation_capability_warning: None,
            notice: String::with_capacity(37),
        });
        let strings = |values: &[String]| {
            std::mem::size_of_val(values) + values.iter().map(String::capacity).sum::<usize>()
        };
        let expected = std::mem::size_of::<PlanKey>()
            + std::mem::size_of::<WindowCompatibility>()
            + 2 * (strings(&key.stations) + strings(&key.metrics))
            + plan.forecasts.capacity() * (std::mem::size_of::<MetricCompatibility>() + 256)
            + plan.stations.capacity() * (std::mem::size_of::<StationCapability>() + 16)
            + plan.notice.capacity();
        assert_eq!(key.estimated_bytes(&plan), expected);
    }
}
