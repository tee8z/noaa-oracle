//! Thin adapter implementing [`oracle_web::WebState`] for [`AppState`] and
//! converting oracle domain models to `oracle-web` UI view models.

use std::{future::Future, pin::Pin, sync::Arc};

use async_trait::async_trait;
use oracle_weather::{
    cache::Cached,
    heavy::HeavyWork,
    weather_data::{self, Station, WeatherData},
};
use oracle_web::{
    AttestationView, EventCounts, EventDetail, EventEntryView, EventForecastedView, EventLineView,
    EventListQuery, EventLookupError, EventObservedView, EventStatus, EventView, EventWeatherView,
    LineLevel, NextAttempt, OverdueEvent, SettlementBlock, WeatherDisplay, WeatherKey, WebState,
};
use time::OffsetDateTime;
use tokio::sync::OwnedSemaphorePermit;
use uuid::Uuid;

use crate::{
    AppState,
    events::{self, Event, EventSummary, Weather, WeatherEntry},
    lines::{self, Line},
    oracle,
};

impl From<events::EventStatus> for EventStatus {
    fn from(status: events::EventStatus) -> Self {
        match status {
            events::EventStatus::Live => Self::Live,
            events::EventStatus::Running => Self::Running,
            events::EventStatus::Completed => Self::Completed,
            events::EventStatus::Signed => Self::Signed,
        }
    }
}

impl From<EventStatus> for events::EventStatus {
    fn from(status: EventStatus) -> Self {
        match status {
            EventStatus::Live => Self::Live,
            EventStatus::Running => Self::Running,
            EventStatus::Completed => Self::Completed,
            EventStatus::Signed => Self::Signed,
        }
    }
}

impl From<events::EventCounts> for EventCounts {
    fn from(counts: events::EventCounts) -> Self {
        Self {
            live: counts.live,
            running: counts.running,
            completed: counts.completed,
            without_entries: counts.without_entries,
            signed: counts.signed,
            unlisted: counts.unlisted,
        }
    }
}

impl From<&EventListQuery> for events::EventListQuery {
    fn from(query: &EventListQuery) -> Self {
        Self {
            status: query.status.map(Into::into),
            include_unlisted: query.include_unlisted,
            before: query.before,
            limit: query.limit,
        }
    }
}

impl From<events::SettlementBlock> for SettlementBlock {
    fn from(block: events::SettlementBlock) -> Self {
        Self {
            code: block.code,
            message: block.message,
            checked_at: block.checked_at,
        }
    }
}

impl From<&SettlementBlock> for events::SettlementBlock {
    fn from(block: &SettlementBlock) -> Self {
        Self {
            code: block.code.clone(),
            message: block.message.clone(),
            checked_at: block.checked_at,
        }
    }
}

impl From<oracle::NextAttempt> for NextAttempt {
    fn from(next: oracle::NextAttempt) -> Self {
        match next {
            oracle::NextAttempt::At(at) => Self::At(at),
            oracle::NextAttempt::NextCollection => Self::NextCollection,
            oracle::NextAttempt::Never => Self::Never,
        }
    }
}

impl From<oracle::OverdueEvent> for OverdueEvent {
    fn from(event: oracle::OverdueEvent) -> Self {
        Self {
            id: event.id,
            locations: event.locations,
            block: event.block.map(Into::into),
            next_attempt: event.next_attempt.map(Into::into),
        }
    }
}

impl From<EventSummary> for EventView {
    fn from(event: EventSummary) -> Self {
        Self {
            id: event.id.to_string(),
            locations: event.locations,
            status: event.status.into(),
            start_observation: event.start_observation_date,
            end_observation: event.end_observation_date,
            signing_date: event.signing_date,
            total_entries: event.total_entries,
            total_allowed_entries: event.total_allowed_entries,
            number_of_places_win: event.number_of_places_win,
            unlisted: event.unlisted,
        }
    }
}

impl From<lines::LineLevel> for LineLevel {
    fn from(level: lines::LineLevel) -> Self {
        match level {
            lines::LineLevel::Station => Self::Station,
            lines::LineLevel::Pooled => Self::Pooled,
        }
    }
}

impl From<Line> for EventLineView {
    fn from(line: Line) -> Self {
        Self {
            target: line.target,
            metric: line.metric,
            lower: line.lower,
            upper: line.upper,
            level: line.level.into(),
            windows: line.windows,
            over: line.over,
            par: line.par,
            under: line.under,
        }
    }
}

impl From<WeatherEntry> for EventEntryView {
    fn from(entry: WeatherEntry) -> Self {
        Self {
            id: entry.id,
            score: entry.score,
            base_score: entry.base_score,
        }
    }
}

impl From<Weather> for EventWeatherView {
    fn from(weather: Weather) -> Self {
        Self {
            station_id: weather.station_id,
            observed: weather.observed.map(|o| EventObservedView {
                temp_low: o.temp_low,
                temp_high: o.temp_high,
                wind_speed: o.wind_speed,
            }),
            forecasted: EventForecastedView {
                temp_low: weather.forecasted.temp_low,
                temp_high: weather.forecasted.temp_high,
                wind_speed: weather.forecasted.wind_speed,
            },
        }
    }
}

impl From<Event> for EventDetail {
    fn from(event: Event) -> Self {
        let attestation = match event.attestation.as_ref() {
            None => AttestationView::Unsigned,
            Some(attestation) => match serde_json::to_value(attestation)
                .ok()
                .and_then(|value| value.as_str().map(str::to_owned))
            {
                Some(hex) => AttestationView::SignedHex(hex),
                None => AttestationView::Signed,
            },
        };
        Self {
            id: event.id,
            signing_date: event.signing_date,
            start_observation_date: event.start_observation_date,
            end_observation_date: event.end_observation_date,
            locations: event.locations,
            number_of_values_per_entry: event.number_of_values_per_entry,
            status: event.status.into(),
            total_allowed_entries: event.total_allowed_entries,
            number_of_places_win: event.number_of_places_win,
            entries: event.entries.into_iter().map(Into::into).collect(),
            readings: event.readings,
            weather: event.weather.into_iter().map(Into::into).collect(),
            outcomes_count: event.event_announcement.locking_points.len(),
            nonce_point: event.nonce_point.to_string(),
            attestation,
            coordinator_pubkey: event.coordinator_pubkey,
            unlisted: event.unlisted,
            settlement_block: event.settlement_block.map(Into::into),
            settled_without_entries_at: event.settled_without_entries_at,
            scoring_rules: event.scoring_rules,
            lines: event.lines.into_iter().map(Into::into).collect(),
        }
    }
}

#[async_trait]
impl WebState for AppState {
    fn public_key_base64(&self) -> String {
        self.oracle.public_key_base64()
    }

    fn npub(&self) -> String {
        self.oracle.npub()
    }

    fn now(&self) -> OffsetDateTime {
        self.oracle.now()
    }

    async fn event_counts(&self, include_unlisted: bool) -> Result<EventCounts, String> {
        self.oracle
            .event_counts(include_unlisted)
            .await
            .map(Into::into)
            .map_err(|error| format!("{error:#}"))
    }

    async fn overdue_events(&self) -> Result<Vec<OverdueEvent>, String> {
        self.oracle
            .overdue_events()
            .await
            .map(|events| events.into_iter().map(Into::into).collect())
            .map_err(|error| format!("{error:#}"))
    }

    async fn event_page(&self, query: &EventListQuery) -> Result<Vec<EventView>, String> {
        let query: events::EventListQuery = query.into();
        self.oracle
            .event_page(&query)
            .await
            .map(|events| events.into_iter().map(Into::into).collect())
            .map_err(|error| format!("{error:#}"))
    }

    async fn get_event(&self, event_id: Uuid) -> Result<EventDetail, EventLookupError> {
        match self.oracle.get_event(event_id).await {
            Ok(event) => Ok(event.into()),
            Err(oracle::Error::EventNotFound(_)) => Err(EventLookupError::NotFound),
            Err(error) => Err(EventLookupError::Unavailable(format!("{error:#}"))),
        }
    }

    fn next_attempt(
        &self,
        event_id: Uuid,
        signing_date: OffsetDateTime,
        block: &SettlementBlock,
    ) -> NextAttempt {
        let domain_block: events::SettlementBlock = block.into();
        self.oracle
            .next_attempt(event_id, signing_date, &domain_block)
            .into()
    }

    fn weather_db(&self) -> &Arc<dyn WeatherData> {
        &self.weather_db
    }

    async fn stations(&self) -> Result<Arc<Vec<Station>>, weather_data::Error> {
        AppState::stations(self).await
    }

    async fn is_known_station(&self, station_id: &str) -> bool {
        AppState::is_known_station(self, station_id).await
    }

    fn data_generation(&self) -> u64 {
        AppState::data_generation(self)
    }

    fn heavy(&self) -> &Arc<HeavyWork> {
        AppState::heavy(self)
    }

    async fn background_turn(&self) -> Option<OwnedSemaphorePermit> {
        AppState::background_turn(self).await
    }

    fn spawn_background(&self, task: Pin<Box<dyn Future<Output = ()> + Send + 'static>>) {
        AppState::spawn(self, task);
    }

    fn cached_forecast(&self, key: &str) -> Cached<String> {
        AppState::cached_forecast(self, key)
    }

    fn cache_forecast(&self, key: String, html: String, generation: u64) {
        AppState::cache_forecast(self, key, html, generation);
    }

    fn forecast_refresh_failed(&self, key: &str) {
        AppState::forecast_refresh_failed(self, key);
    }

    fn cached_weather(&self, key: &WeatherKey) -> Cached<Arc<Vec<WeatherDisplay>>> {
        AppState::cached_weather(self, key)
    }

    fn cache_weather(&self, key: WeatherKey, weather: Arc<Vec<WeatherDisplay>>, generation: u64) {
        AppState::cache_weather(self, key, weather, generation);
    }

    fn weather_refresh_failed(&self, key: &WeatherKey) {
        AppState::weather_refresh_failed(self, key);
    }

    fn recent_weather(&self) -> Vec<WeatherKey> {
        AppState::recent_weather(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dlctix::secp::MaybeScalar;

    #[test]
    fn event_conversion_preserves_hex_attestation_and_fields() {
        let start = time::macros::datetime!(2026-09-25 16:46:51 UTC);
        let rfc3339 = |t: OffsetDateTime| {
            t.format(&time::format_description::well_known::Rfc3339)
                .unwrap()
        };
        let mut event: Event = serde_json::from_value(serde_json::json!({
            "id": Uuid::now_v7(),
            "signing_date": rfc3339(start + time::Duration::minutes(15)),
            "start_observation_date": rfc3339(start),
            "end_observation_date": rfc3339(start + time::Duration::minutes(10)),
            "locations": ["KDEN"],
            "number_of_values_per_entry": 3,
            "status": "Signed",
            "total_allowed_entries": 3,
            "entry_ids": [],
            "number_of_places_win": 1,
            "entries": [],
            "source": "noaa_weather",
            "readings": [],
            "weather": [],
            "nonce_point": "03d0d3a122dab2922858fd9e61c2745723fabcdbb397cc077edc51e0b11073163f",
            "event_announcement": {"locking_points": [], "expiry": 1_790_442_111},
            "attestation": null,
            "coordinator_pubkey": "npub1test",
            "scoring_fields": ["temp_high"],
        }))
        .unwrap();
        event.attestation = Some(MaybeScalar::from_slice(&[7; 32]).unwrap());
        let detail: EventDetail = event.into();
        assert_eq!(
            detail.attestation,
            AttestationView::SignedHex("07".repeat(32))
        );
        assert_eq!(detail.status, EventStatus::Signed);
        assert_eq!(detail.coordinator_pubkey, "npub1test");
    }
}
