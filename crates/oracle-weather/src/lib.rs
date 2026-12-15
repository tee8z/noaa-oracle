//! Weather data queries, Parquet/DuckDB storage, NOAA outcome sources,
//! scoring rules, calendar math, caches, and heavy-work admission.

pub mod app_error;
pub mod cache;
pub mod calendar;
pub mod file_access;
pub mod heavy;
pub mod query;
pub mod scoring;
pub mod sources;
pub mod weather_data;

pub use app_error::AppError;
pub use file_access::{FileData, FileParams, ParquetFileName};
pub use query::{
    DEFAULT_WINDOW, ForecastRequest, MAX_STATIONS, MAX_WINDOW, ObservationRequest,
    PUBLIC_FORECAST_HISTORY, TemperatureUnit, bounded_window, split_station_ids,
};
pub use scoring::{
    Band, ScoringRules, StreakConfig, StreakEliminationReason, StreakPickMode, StreakPickOutcome,
    StreakPrediction, StreakStanding, ValueOptions,
};
pub use weather_data::{DailyObservation, Forecast, Observation, Station, WeatherData};
