//! NOAA Oracle: serves weather data from parquet files, tracks DLC events
//! in SQLite, and attests outcomes.
//!
//! The library exposes what the binary and the integration tests need:
//! configuration, the router, the event types on the wire, and the
//! capabilities that back them.

pub mod auth;
pub mod config;
pub mod database;
pub mod events;
pub mod lines;
pub mod metrics;
pub mod oracle;
pub mod publication;
pub mod request_context;
pub mod routes;
pub mod signing;
mod startup;
pub mod statement;
pub mod telemetry;
mod web_adapter;

pub use oracle_weather::{
    AppError, DailyObservation, FileData, FileParams, Forecast, ForecastRequest, Observation,
    ObservationRequest, ParquetFileName, ScoringRules, Station, StreakConfig,
    StreakEliminationReason, StreakPickMode, StreakPickOutcome, StreakPrediction, StreakStanding,
    TemperatureUnit, WeatherData, app_error, cache, calendar, file_access, heavy, scoring, sources,
    weather_data,
};

pub use config::{Cli, Configuration, setup_logger};
pub use database::Database;
pub use events::{
    AddEventEntries, AddEventEntry, CaptainPick, CreateEvent, Event, EventRoundsResponse,
    EventStatus, EventSummary, ScoringField, StreakRoundPick, StreakRoundStatus, StreakRoundView,
    SubmitStreakPick, ValueOptions, Weather, WeatherChoices, WeatherEntry,
};
pub use startup::{AppParts, AppState, Background, EtlRejected, app, run_until_stop};
