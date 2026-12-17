use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use log::{debug, error, info, warn};
use nostr::nips::nip19::ToBech32;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::json;
use std::sync::Arc;
use time::Duration;
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::{
    AppState, EtlRejected,
    auth::{SignedCoordinator, SignedUploader},
    database::{WriteError, is_sqlite_busy},
    events::MAX_LOCATIONS,
    events::{
        AddEventEntries, CreateEvent, EntryRejection, Event, EventFilter, EventRoundsResponse,
        EventSummary, StreakPickRejection, StreakRoundPick, SubmitStreakPick, WeatherEntry,
    },
    lines::{Line, LinePair},
    oracle::{Error, Oracle},
    sources::{Metric, ObservationWindow, ParRule},
};

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct Base64Pubkey {
    /// base64 of the compressed SEC1 public key: a parity byte (`0x02` or
    /// `0x03`) followed by the big-endian X coordinate.
    pub key: String,
    /// Where the oracle publishes announcements and attestations, when it
    /// does (see `docs/NOSTR.md`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nostr: Option<NostrPublishing>,
}

/// The oracle's Nostr publishing identity. A separate key from the
/// attestation key; it only signs the relay events.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct NostrPublishing {
    /// x-only public key, hex: the `authors` filter for the oracle's events
    pub pubkey: String,
    pub npub: String,
    /// Relays the oracle publishes to
    pub relays: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct Pubkey {
    /// nostr npub in string format
    pub key: String,
}

/// Error body for every oracle route.
#[derive(Debug, Serialize, ToSchema)]
pub struct ErrorBody {
    pub error: String,
}

#[utoipa::path(
    get,
    path = "/oracle/pubkey",
    responses(
        (status = OK, description = "The oracle's attestation public key, and its Nostr publishing key when it publishes to relays", body = Base64Pubkey),
    ))]
pub async fn get_pubkey(State(state): State<Arc<AppState>>) -> Json<Base64Pubkey> {
    Json(Base64Pubkey {
        key: state.oracle.public_key_base64(),
        nostr: state.oracle.publication().map(|publication| {
            let Ok(npub) = publication.public_key.to_bech32();
            NostrPublishing {
                pubkey: publication.public_key.to_hex(),
                npub,
                relays: publication.relays.clone(),
            }
        }),
    })
}

#[utoipa::path(
    get,
    path = "/oracle/npub",
    responses(
        (status = OK, description = "The oracle's attestation key as an npub. Relay events are signed by the separate key in `/oracle/pubkey`", body = Pubkey),
    ))]
pub async fn get_npub(State(state): State<Arc<AppState>>) -> Json<Pubkey> {
    Json(Pubkey {
        key: state.oracle.npub(),
    })
}

/// A data source events can attest to.
#[derive(Debug, Serialize, ToSchema)]
pub struct SourceInfo {
    /// Value for `CreateEvent.source`
    pub id: &'static str,
    /// Metric ids usable in `scoring_fields` and picks, with their par rules
    pub metrics: Vec<Metric>,
    /// Metrics scored when an event names none
    pub default_metrics: Vec<&'static str>,
    /// Whether events without a `source` use this one
    pub default: bool,
}

#[utoipa::path(
    get,
    path = "/oracle/sources",
    responses(
        (status = OK, description = "Data sources and the metrics each can score", body = Vec<SourceInfo>),
    ))]
pub async fn list_sources(State(state): State<Arc<AppState>>) -> Json<Vec<SourceInfo>> {
    let sources = state.oracle.sources();
    let default = sources.default_source().id();
    Json(
        sources
            .all()
            .map(|source| SourceInfo {
                id: source.id().as_str(),
                metrics: source.metrics().to_vec(),
                default_metrics: source.default_metrics(),
                default: source.id() == default,
            })
            .collect(),
    )
}

/// Which lines to show.
#[derive(Debug, Clone, Deserialize, IntoParams)]
pub struct LinesQuery {
    /// Comma separated targets, at most 50
    pub targets: String,
    /// Comma separated metric ids; defaults to the source's default metrics
    pub metrics: Option<String>,
    /// Source id; defaults to the default source
    pub source: Option<String>,
    /// Length of the event window, in hours; defaults to 24
    pub window_hours: Option<i64>,
}

/// The lines an event created now would copy.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct CurrentLines {
    pub lines: Vec<Line>,
    /// `target/metric` pairs without a line yet
    pub missing: Vec<String>,
}

#[utoipa::path(
    get,
    path = "/oracle/lines",
    params(LinesQuery),
    responses(
        (status = OK, description = "The line each target and metric would score against if an event were created now", body = CurrentLines),
        (status = BAD_REQUEST, description = "Unknown source, target, or metric, or a metric without lines", body = ErrorBody),
    ))]
pub async fn current_lines(
    State(state): State<Arc<AppState>>,
    Query(query): Query<LinesQuery>,
) -> Response {
    let request = match LinesRequest::new(&state.oracle, &query) {
        Ok(request) => request,
        Err(error) => return bad_request(error),
    };
    match state
        .oracle
        .current_lines(
            request.source,
            request.window,
            &request.targets,
            &request.metrics,
        )
        .await
    {
        Ok(Ok(lines)) => Json(CurrentLines {
            lines,
            missing: vec![],
        })
        .into_response(),
        Ok(Err(missing)) => Json(CurrentLines {
            lines: vec![],
            missing,
        })
        .into_response(),
        Err(error) => error.into_response(),
    }
}

#[utoipa::path(
    get,
    path = "/oracle/lines/history",
    params(LinesQuery),
    responses(
        (status = OK, description = "The forecast and observation of each window in the last 30 days that lines are fitted on, oldest first per target and metric. A window without both is left out", body = Vec<LinePair>),
        (status = BAD_REQUEST, description = "Unknown source, target, or metric, or a metric without lines", body = ErrorBody),
    ))]
pub async fn line_history(
    State(state): State<Arc<AppState>>,
    Query(query): Query<LinesQuery>,
) -> Response {
    let request = match LinesRequest::new(&state.oracle, &query) {
        Ok(request) => request,
        Err(error) => return bad_request(error),
    };
    match state
        .oracle
        .line_history(
            request.source,
            request.window,
            &request.targets,
            &request.metrics,
        )
        .await
    {
        Ok(pairs) => Json(pairs).into_response(),
        Err(error) => error.into_response(),
    }
}

/// A checked [`LinesQuery`].
struct LinesRequest<'a> {
    source: &'a str,
    targets: Vec<String>,
    metrics: Vec<String>,
    /// From now, for the length asked for.
    window: ObservationWindow,
}

impl<'a> LinesRequest<'a> {
    fn new(oracle: &'a Oracle, query: &LinesQuery) -> Result<Self, String> {
        let sources = oracle.sources();
        let source = match &query.source {
            Some(id) => sources
                .get(id)
                .ok_or_else(|| format!("unknown source {id:?}"))?,
            None => sources.default_source(),
        };
        let list = |values: &str| -> Vec<String> {
            values
                .split(',')
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .collect()
        };
        let targets = list(&query.targets);
        if targets.is_empty() || targets.len() > MAX_LOCATIONS {
            return Err(format!("targets must list 1 to {MAX_LOCATIONS} targets"));
        }
        if let Some(error) = targets
            .iter()
            .find_map(|target| source.validate_target(target).err())
        {
            return Err(error.to_string());
        }
        let metrics = match &query.metrics {
            Some(metrics) => list(metrics),
            None => source
                .default_metrics()
                .into_iter()
                .map(str::to_owned)
                .collect(),
        };
        if let Some(metric) = metrics.iter().find(|metric| {
            !source
                .metric(metric)
                .is_some_and(|metric| metric.calibrated || metric.par == ParRule::Categorical)
        }) {
            return Err(format!(
                "{metric:?} is not a metric of this source with lines"
            ));
        }
        let hours = query.window_hours.unwrap_or(24);
        if !(1..=24 * 14).contains(&hours) {
            return Err("window_hours must be between 1 and 336".into());
        }
        let start = oracle.now();
        Ok(Self {
            source: source.id().as_str(),
            targets,
            metrics,
            window: ObservationWindow {
                start,
                end: start + Duration::hours(hours),
            },
        })
    }
}

#[utoipa::path(
    get,
    path = "/oracle/events",
    params(EventFilter),
    responses(
        (status = OK, description = "Newest events first, at most 100", body = Vec<EventSummary>),
        (status = BAD_REQUEST, description = "Invalid event id in the filter", body = ErrorBody),
    ))]
pub async fn list_events(
    State(state): State<Arc<AppState>>,
    Query(filter): Query<EventFilter>,
) -> Result<Json<Vec<EventSummary>>, Error> {
    state.oracle.list_events(filter).await.map(Json)
}

#[utoipa::path(
    post,
    path = "/oracle/events",
    request_body = CreateEvent,
    responses(
        (status = OK, description = "Created event with its announcement", body = Event),
        (status = BAD_REQUEST, description = "Invalid event", body = ErrorBody),
        (status = UNAUTHORIZED, description = "Missing, stale, replayed, or mismatched NIP-98 authorization"),
        (status = FORBIDDEN, description = "Signer is not an allowed coordinator"),
        (status = SERVICE_UNAVAILABLE, description = "The oracle is shutting down or its write queue is full; retry later", body = ErrorBody),
    ))]
pub async fn create_event(
    State(state): State<Arc<AppState>>,
    SignedCoordinator(signed): SignedCoordinator,
) -> Response {
    let event: CreateEvent = match json_body(&signed.body) {
        Ok(event) => event,
        Err(rejection) => return rejection,
    };
    state
        .oracle
        .create_event(signed.pubkey, event)
        .await
        .map(Json)
        .into_response()
}

#[utoipa::path(
    get,
    path = "/oracle/events/{event_id}",
    params(
        ("event_id" = Uuid, Path, description = "ID of a weather event the oracle is tracking"),
    ),
    responses(
        (status = OK, description = "Event with entries, readings, and announcement", body = Event),
        (status = NOT_FOUND, description = "Event not found", body = ErrorBody),
    ))]
pub async fn get_event(
    State(state): State<Arc<AppState>>,
    Path(event_id): Path<Uuid>,
) -> Result<Json<Event>, Error> {
    state.oracle.get_event(event_id).await.map(Json)
}

#[utoipa::path(
    post,
    path = "/oracle/events/{event_id}/entries",
    request_body = AddEventEntries,
    responses(
        (status = OK, description = "Stored entries", body = Vec<WeatherEntry>),
        (status = BAD_REQUEST, description = "Invalid entries", body = ErrorBody),
        (status = UNAUTHORIZED, description = "Missing, stale, replayed, or mismatched NIP-98 authorization"),
        (status = FORBIDDEN, description = "Signer is not this event's coordinator"),
        (status = CONFLICT, description = "Entries were already submitted", body = ErrorBody),
        (status = SERVICE_UNAVAILABLE, description = "The oracle is shutting down or its write queue is full; retry later", body = ErrorBody),
    ))]
pub async fn add_event_entries(
    State(state): State<Arc<AppState>>,
    Path(event_id): Path<Uuid>,
    SignedCoordinator(signed): SignedCoordinator,
) -> Response {
    let body: AddEventEntries = match json_body(&signed.body) {
        Ok(body) => body,
        Err(rejection) => return rejection,
    };
    if body.event_id != event_id {
        return bad_request(format!(
            "entries are for event {} but were posted to event {event_id}",
            body.event_id
        ));
    }
    state
        .oracle
        .register_entries(signed.pubkey, event_id, body.entries, body.opening_picks)
        .await
        .map(Json)
        .into_response()
}

#[utoipa::path(
    get,
    path = "/oracle/events/{event_id}/entries/{entry_id}",
    params(
        ("event_id" = Uuid, Path, description = "ID of a weather event the oracle is tracking"),
        ("entry_id" = Uuid, Path, description = "ID of an entry in that event"),
    ),
    responses(
        (status = OK, description = "The entry", body = WeatherEntry),
        (status = NOT_FOUND, description = "Entry not found", body = ErrorBody),
    ))]
pub async fn get_event_entry(
    State(state): State<Arc<AppState>>,
    Path((event_id, entry_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<WeatherEntry>, Error> {
    state
        .oracle
        .get_event_entry(event_id, entry_id)
        .await
        .map(Json)
}

#[utoipa::path(
    get,
    path = "/oracle/events/{event_id}/rounds",
    params(
        ("event_id" = Uuid, Path, description = "ID of a Streak event"),
    ),
    responses(
        (status = OK, description = "Round schedule, frozen lines, readings and standings. Only the signing coordinator sees picks before lock.", body = EventRoundsResponse),
        (status = BAD_REQUEST, description = "Event is not a streak event", body = ErrorBody),
        (status = NOT_FOUND, description = "Event not found", body = ErrorBody),
    ))]
pub async fn get_event_rounds(
    State(state): State<Arc<AppState>>,
    Path(event_id): Path<Uuid>,
    auth: Result<SignedCoordinator, crate::auth::AuthError>,
) -> Response {
    let viewer = match auth {
        Ok(SignedCoordinator(signed)) => Some(signed.pubkey),
        Err(crate::auth::AuthError::Missing) => None,
        Err(error) => return error.into_response(),
    };
    let result = state
        .oracle
        .get_event_rounds_for(event_id, viewer)
        .await
        .map(Json);
    (
        [(axum::http::header::CACHE_CONTROL, "private, no-store")],
        result,
    )
        .into_response()
}

#[utoipa::path(
    post,
    path = "/oracle/events/{event_id}/rounds/{round_number}/picks",
    params(
        ("event_id" = Uuid, Path, description = "ID of a Streak event"),
        ("round_number" = u32, Path, description = "1-based round number"),
    ),
    request_body = SubmitStreakPick,
    responses(
        (status = OK, description = "Stored or updated weekly pick", body = StreakRoundPick),
        (status = BAD_REQUEST, description = "Invalid pick or round closed", body = ErrorBody),
        (status = UNAUTHORIZED, description = "Missing, stale, replayed, or mismatched NIP-98 authorization"),
        (status = FORBIDDEN, description = "Signer is not this event's coordinator"),
        (status = NOT_FOUND, description = "Event or entry not found", body = ErrorBody),
        (status = SERVICE_UNAVAILABLE, description = "The oracle is shutting down or its write queue is full; retry later", body = ErrorBody),
    ))]
pub async fn submit_streak_pick(
    State(state): State<Arc<AppState>>,
    Path((event_id, round_number)): Path<(Uuid, u32)>,
    SignedCoordinator(signed): SignedCoordinator,
) -> Response {
    let pick: SubmitStreakPick = match json_body(&signed.body) {
        Ok(pick) => pick,
        Err(rejection) => return rejection,
    };
    state
        .oracle
        .submit_streak_pick(signed.pubkey, event_id, round_number, pick)
        .await
        .map(Json)
        .into_response()
}

#[utoipa::path(
    post,
    path = "/oracle/update",
    responses(
        (status = ACCEPTED, description = "Processing started in the background"),
        (status = UNAUTHORIZED, description = "Missing or invalid NIP-98 authorization"),
        (status = FORBIDDEN, description = "Signer is not an allowed uploader"),
        (status = CONFLICT, description = "Processing is already running"),
        (status = SERVICE_UNAVAILABLE, description = "The oracle is shutting down"),
    ))]
pub async fn update_data(
    State(state): State<Arc<AppState>>,
    SignedUploader(signed): SignedUploader,
) -> Response {
    let _ = signed;
    match state.start_etl() {
        Ok(etl_process_id) => {
            info!("accepted etl process: {etl_process_id}");
            StatusCode::ACCEPTED.into_response()
        }
        Err(EtlRejected::AlreadyRunning) => StatusCode::CONFLICT.into_response(),
        Err(EtlRejected::ShuttingDown) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
    }
}

#[expect(
    clippy::result_large_err,
    reason = "the rejection is returned straight to axum; boxing it only adds an allocation"
)]
fn json_body<T: DeserializeOwned>(body: &[u8]) -> Result<T, Response> {
    serde_json::from_slice(body).map_err(|error| bad_request(format!("invalid JSON body: {error}")))
}

fn bad_request(message: String) -> Response {
    (StatusCode::BAD_REQUEST, Json(json!({ "error": message }))).into_response()
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let status = match &self {
            Error::EventNotFound(_)
            | Error::EntryNotFound { .. }
            | Error::InvalidStreakPick(StreakPickRejection::EntryNotFound { .. }) => {
                StatusCode::NOT_FOUND
            }
            Error::InvalidEvent(_) | Error::InvalidFilter(_) | Error::InvalidStreakPick(_) => {
                StatusCode::BAD_REQUEST
            }
            Error::InvalidEntries(EntryRejection::AlreadySubmitted) => StatusCode::CONFLICT,
            Error::InvalidEntries(_) => StatusCode::BAD_REQUEST,
            Error::WrongCoordinator(_) => StatusCode::FORBIDDEN,
            // Rejected before admission or locked out across processes: nothing was
            // written, so the caller can retry once the queue or lock clears.
            Error::Write(WriteError::Unavailable) => StatusCode::SERVICE_UNAVAILABLE,
            Error::Write(WriteError::Database(sqlx_error)) if is_sqlite_busy(sqlx_error) => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            Error::Read(sqlx_error) if is_sqlite_busy(sqlx_error) => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            Error::Write(
                WriteError::OutcomeUnknown | WriteError::Database(_) | WriteError::Invariant(_),
            )
            | Error::UnknownSource { .. }
            | Error::Key(_)
            | Error::KeyMismatch { .. }
            | Error::SharedPublishingKey
            | Error::Read(_)
            | Error::Source(_)
            | Error::Attest { .. }
            | Error::Score(_)
            | Error::Task(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        let message = match &self {
            Error::Write(WriteError::Unavailable) => {
                String::from("oracle is not accepting writes right now; retry later")
            }
            Error::Write(WriteError::Database(sqlx_error)) if is_sqlite_busy(sqlx_error) => {
                String::from("oracle database is busy; retry later")
            }
            Error::Read(sqlx_error) if is_sqlite_busy(sqlx_error) => {
                String::from("oracle database is busy; retry later")
            }
            // Admitted but the reply was lost: the write may have committed.
            Error::Write(WriteError::OutcomeUnknown) => {
                String::from("write outcome unknown; check the event before retrying")
            }
            _ if status == StatusCode::INTERNAL_SERVER_ERROR => {
                String::from("internal server error")
            }
            _ => self.to_string(),
        };
        if status.is_server_error() {
            error!("oracle request failed: {:#}", anyhow::Error::from(self));
        } else if matches!(self, Error::EventNotFound(_) | Error::EntryNotFound { .. }) {
            // The coordinator looks an event up before creating it, so a
            // missing one is routine.
            debug!("oracle request rejected: {self}");
        } else {
            warn!("oracle request rejected: {self}");
        }
        (status, Json(json!({ "error": message }))).into_response()
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::fmt;

    use axum::body::to_bytes;

    use super::*;

    #[derive(Debug)]
    struct FakeBusyDbError;

    impl fmt::Display for FakeBusyDbError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("database is locked (private path detail)")
        }
    }

    impl std::error::Error for FakeBusyDbError {}

    impl sqlx::error::DatabaseError for FakeBusyDbError {
        fn message(&self) -> &str {
            "database is locked"
        }

        fn code(&self) -> Option<Cow<'_, str>> {
            Some(Cow::Borrowed("5"))
        }

        fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
            self
        }

        fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
            self
        }

        fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
            self
        }

        fn kind(&self) -> sqlx::error::ErrorKind {
            sqlx::error::ErrorKind::Other
        }
    }

    #[tokio::test]
    async fn write_and_busy_errors_map_to_expected_http_statuses() {
        for (error, expected_status, expected_message) in [
            (
                Error::Write(WriteError::Unavailable),
                StatusCode::SERVICE_UNAVAILABLE,
                "oracle is not accepting writes right now; retry later",
            ),
            (
                Error::Write(WriteError::Database(sqlx::Error::Database(Box::new(
                    FakeBusyDbError,
                )))),
                StatusCode::SERVICE_UNAVAILABLE,
                "oracle database is busy; retry later",
            ),
            (
                Error::Read(Box::new(sqlx::Error::Database(Box::new(FakeBusyDbError)))),
                StatusCode::SERVICE_UNAVAILABLE,
                "oracle database is busy; retry later",
            ),
            (
                Error::Write(WriteError::OutcomeUnknown),
                StatusCode::INTERNAL_SERVER_ERROR,
                "write outcome unknown; check the event before retrying",
            ),
            (
                Error::Write(WriteError::Database(sqlx::Error::Protocol(
                    "private sqlite detail".into(),
                ))),
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal server error",
            ),
            (
                Error::Write(WriteError::Invariant("internal invariant")),
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal server error",
            ),
        ] {
            let response = error.into_response();
            assert_eq!(response.status(), expected_status);
            let body = to_bytes(response.into_body(), 1024).await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(body, json!({ "error": expected_message }));
        }
    }
}
