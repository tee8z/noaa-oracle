//! Shared weather query request types and public window bounds.

use core::fmt;
use serde::{Deserialize, Serialize};
use time::{Duration, OffsetDateTime};
use utoipa::{IntoParams, ToSchema};

use crate::{AppError, file_access::FileParams, weather_data::DERIVED_WINDOW};

/// Stations one public query may name.
pub const MAX_STATIONS: usize = 100;
/// Longest time range one public query may cover.
pub const MAX_WINDOW: Duration = Duration::days(31);
/// Range used when a query gives no bounds.
pub const DEFAULT_WINDOW: Duration = Duration::days(7);
/// How far back the forecast issues a public query reads may begin: as far
/// as query-ready copies of the published files reach. Older issues would
/// be read from the published files, seconds and a gigabyte or more per
/// request; they remain downloadable from `/files`.
pub const PUBLIC_FORECAST_HISTORY: Duration = DERIVED_WINDOW;

/// Splits a comma separated list, dropping blanks. Validation happens in
/// the weather layer before any id reaches SQL.
pub fn split_station_ids(station_ids: &str) -> Vec<String> {
    station_ids
        .split(',')
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Fills in missing bounds around `now` and rejects ranges longer than
/// [`MAX_WINDOW`], so a public query never scans all history.
pub fn bounded_window(
    start: Option<OffsetDateTime>,
    end: Option<OffsetDateTime>,
    now: OffsetDateTime,
) -> Result<(OffsetDateTime, OffsetDateTime), AppError> {
    let (start, end) = match (start, end) {
        (Some(start), Some(end)) => (start, end),
        (Some(start), None) => (start, start.saturating_add(DEFAULT_WINDOW)),
        (None, Some(end)) => (end.saturating_sub(DEFAULT_WINDOW), end),
        (None, None) => (now - DEFAULT_WINDOW, now),
    };
    if end < start || end - start > MAX_WINDOW {
        return Err(AppError::InvalidRequest(format!(
            "time range must be ordered and at most {} days",
            MAX_WINDOW.whole_days()
        )));
    }
    Ok((start, end))
}

#[derive(Clone, Serialize, Deserialize, IntoParams)]
pub struct ForecastRequest {
    /// Start of the forecast period (the time being forecast)
    #[serde(with = "time::serde::rfc3339::option")]
    #[serde(default)]
    pub start: Option<OffsetDateTime>,
    /// End of the forecast period (the time being forecast)
    #[serde(with = "time::serde::rfc3339::option")]
    #[serde(default)]
    pub end: Option<OffsetDateTime>,
    /// Start of when the forecast was generated/made
    #[serde(with = "time::serde::rfc3339::option")]
    #[serde(default)]
    pub generated_start: Option<OffsetDateTime>,
    /// End of when the forecast was generated/made
    #[serde(with = "time::serde::rfc3339::option")]
    #[serde(default)]
    pub generated_end: Option<OffsetDateTime>,
    pub station_ids: String,
    #[serde(default)]
    pub temperature_unit: TemperatureUnit,
}

impl ForecastRequest {
    pub fn station_ids(&self) -> Vec<String> {
        split_station_ids(&self.station_ids)
    }
}

impl From<&ForecastRequest> for FileParams {
    fn from(value: &ForecastRequest) -> Self {
        FileParams {
            start: value.start,
            end: value.end,
            observations: Some(false),
            forecasts: Some(true),
            storms: None,
        }
    }
}

#[derive(Clone, Serialize, Deserialize, IntoParams)]
pub struct ObservationRequest {
    #[serde(with = "time::serde::rfc3339::option")]
    #[serde(default)]
    pub start: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    #[serde(default)]
    pub end: Option<OffsetDateTime>,
    pub station_ids: String,
    #[serde(default)]
    pub temperature_unit: TemperatureUnit,
}

impl ObservationRequest {
    pub fn station_ids(&self) -> Vec<String> {
        split_station_ids(&self.station_ids)
    }
}

impl From<&ObservationRequest> for FileParams {
    fn from(value: &ObservationRequest) -> Self {
        FileParams {
            start: value.start,
            end: value.end,
            observations: Some(true),
            forecasts: Some(false),
            storms: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash, ToSchema)]
#[serde(rename_all = "lowercase")]
pub enum TemperatureUnit {
    Celsius,
    #[default]
    Fahrenheit,
}

impl fmt::Display for TemperatureUnit {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            TemperatureUnit::Celsius => write!(f, "celsius"),
            TemperatureUnit::Fahrenheit => write!(f, "fahrenheit"),
        }
    }
}
