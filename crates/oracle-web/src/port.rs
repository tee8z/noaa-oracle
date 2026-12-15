//! Port trait and UI view models decoupling `oracle-web` from `oracle`'s
//! database, signing, and domain orchestration internals.

use std::{future::Future, pin::Pin, sync::Arc};

use async_trait::async_trait;
use oracle_weather::{
    cache::Cached,
    heavy::HeavyWork,
    scoring::ScoringRules,
    sources::Reading,
    weather_data::{self, Station, WeatherData},
};
use time::OffsetDateTime;
use tokio::sync::OwnedSemaphorePermit;
use uuid::Uuid;

use crate::{routes::WeatherKey, templates::fragments::WeatherDisplay};

/// Event lifecycle status for UI filtering and badges.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum EventStatus {
    #[default]
    Live,
    Running,
    Completed,
    Signed,
}

impl EventStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Signed => "signed",
        }
    }
}

/// Event counts by status for dashboard cards and filter chips.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EventCounts {
    pub live: usize,
    pub running: usize,
    pub completed: usize,
    pub without_entries: usize,
    pub signed: usize,
    pub unlisted: usize,
}

impl EventCounts {
    pub fn of(&self, status: Option<EventStatus>) -> usize {
        match status {
            None => self.live + self.running + self.completed + self.without_entries + self.signed,
            Some(EventStatus::Live) => self.live,
            Some(EventStatus::Running) => self.running,
            Some(EventStatus::Completed) => self.completed,
            Some(EventStatus::Signed) => self.signed,
        }
    }
}

/// Paginated event list query passed from UI filters to the oracle store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventListQuery {
    pub status: Option<EventStatus>,
    pub include_unlisted: bool,
    pub before: Option<Uuid>,
    pub limit: usize,
}

/// Event row rendered on `/events`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventView {
    pub id: String,
    pub locations: Vec<String>,
    pub status: EventStatus,
    pub start_observation: OffsetDateTime,
    pub end_observation: OffsetDateTime,
    pub signing_date: OffsetDateTime,
    pub total_entries: i64,
    pub total_allowed_entries: i64,
    pub number_of_places_win: i64,
    pub unlisted: bool,
}

/// Latest persisted settlement hold shown on operator views.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettlementBlock {
    pub code: String,
    pub message: String,
    pub checked_at: OffsetDateTime,
}

/// Scheduled next settlement attempt shown on operator views.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NextAttempt {
    At(OffsetDateTime),
    NextCollection,
    Never,
}

/// Overdue unsigned event shown on the operator dashboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverdueEvent {
    pub id: Uuid,
    pub locations: Vec<String>,
    pub block: Option<SettlementBlock>,
    pub next_attempt: Option<NextAttempt>,
}

/// Whose history a Par line was fitted on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineLevel {
    Station,
    Pooled,
}

/// Par line row displayed on the event detail page.
#[derive(Debug, Clone, PartialEq)]
pub struct EventLineView {
    pub target: String,
    pub metric: String,
    pub lower: f64,
    pub upper: f64,
    pub level: LineLevel,
    pub windows: i64,
    pub over: i64,
    pub par: i64,
    pub under: i64,
}

/// Entry row displayed on the event detail page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventEntryView {
    pub id: Uuid,
    pub score: Option<i64>,
    pub base_score: Option<i64>,
}

/// Observed NOAA summary for a station during an event window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventObservedView {
    pub temp_low: i64,
    pub temp_high: i64,
    pub wind_speed: Option<i64>,
}

/// Forecasted NOAA baseline for a station during an event window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventForecastedView {
    pub temp_low: i64,
    pub temp_high: i64,
    pub wind_speed: Option<i64>,
}

/// Station weather comparison row on the event detail page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventWeatherView {
    pub station_id: String,
    pub observed: Option<EventObservedView>,
    pub forecasted: EventForecastedView,
}

/// Event attestation display state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttestationView {
    Unsigned,
    SignedHex(String),
    Signed,
}

impl AttestationView {
    pub fn is_signed(&self) -> bool {
        !matches!(self, Self::Unsigned)
    }
}

/// Full event data rendered by `/events/{event_id}`.
#[derive(Debug, Clone, PartialEq)]
pub struct EventDetail {
    pub id: Uuid,
    pub signing_date: OffsetDateTime,
    pub start_observation_date: OffsetDateTime,
    pub end_observation_date: OffsetDateTime,
    pub locations: Vec<String>,
    pub number_of_values_per_entry: i64,
    pub status: EventStatus,
    pub total_allowed_entries: i64,
    pub number_of_places_win: i64,
    pub entries: Vec<EventEntryView>,
    pub readings: Vec<Reading>,
    pub weather: Vec<EventWeatherView>,
    pub outcomes_count: usize,
    pub nonce_point: String,
    pub attestation: AttestationView,
    pub coordinator_pubkey: String,
    pub unlisted: bool,
    pub settlement_block: Option<SettlementBlock>,
    pub settled_without_entries_at: Option<OffsetDateTime>,
    pub scoring_rules: ScoringRules,
    pub lines: Vec<EventLineView>,
}

/// Lookup error returned by [`WebState::get_event`].
#[derive(Debug, thiserror::Error)]
pub enum EventLookupError {
    #[error("event not found")]
    NotFound,
    #[error("{0}")]
    Unavailable(String),
}

/// Minimal state seam required by `oracle-web` handlers and cache warming.
#[async_trait]
pub trait WebState: Send + Sync + 'static {
    fn public_key_base64(&self) -> String;
    fn npub(&self) -> String;
    fn now(&self) -> OffsetDateTime;

    async fn event_counts(&self, include_unlisted: bool) -> Result<EventCounts, String>;
    async fn overdue_events(&self) -> Result<Vec<OverdueEvent>, String>;
    async fn event_page(&self, query: &EventListQuery) -> Result<Vec<EventView>, String>;
    async fn get_event(&self, event_id: Uuid) -> Result<EventDetail, EventLookupError>;
    fn next_attempt(
        &self,
        event_id: Uuid,
        signing_date: OffsetDateTime,
        block: &SettlementBlock,
    ) -> NextAttempt;

    fn weather_db(&self) -> &Arc<dyn WeatherData>;
    async fn stations(&self) -> Result<Arc<Vec<Station>>, weather_data::Error>;
    async fn is_known_station(&self, station_id: &str) -> bool {
        self.stations().await.is_ok_and(|stations| {
            stations
                .iter()
                .any(|station| station.station_id == station_id)
        })
    }

    fn data_generation(&self) -> u64;
    fn heavy(&self) -> &Arc<HeavyWork>;
    async fn background_turn(&self) -> Option<OwnedSemaphorePermit>;
    fn spawn_background(&self, task: Pin<Box<dyn Future<Output = ()> + Send + 'static>>);

    fn cached_forecast(&self, key: &str) -> Cached<String>;
    fn cache_forecast(&self, key: String, html: String, generation: u64);
    fn forecast_refresh_failed(&self, key: &str);

    fn cached_weather(&self, key: &WeatherKey) -> Cached<Arc<Vec<WeatherDisplay>>>;
    fn cache_weather(&self, key: WeatherKey, weather: Arc<Vec<WeatherDisplay>>, generation: u64);
    fn weather_refresh_failed(&self, key: &WeatherKey);
    fn recent_weather(&self) -> Vec<WeatherKey>;
}
