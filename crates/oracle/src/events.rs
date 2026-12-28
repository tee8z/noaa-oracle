//! Events: the wire contract and the validated domain forms.
//!
//! The contract is source independent. An event names a data `source`, the
//! `locations` (targets) it watches, and the metrics (`scoring_fields`) it
//! scores. Entries are lists of [`Pick`]s: `Over`, `Par`, or `Under` the
//! source's baseline for a `(target, metric)`. The oracle attests the
//! ranking of entries, so the attestation does not depend on the data; see
//! `docs/attestation.md`.
//!
//! NOAA-shaped fields remain for existing clients: entries may send
//! [`WeatherChoices`] instead of picks, and responses carry `weather` rows
//! and `expected_observations` for NOAA events. Both are converted at this
//! boundary, so scoring and storage only see picks and readings. Field
//! names, optionality, and RFC 3339 dates stay stable; the contract test
//! posts the coordinator's exact JSON.
//!
//! Every rule for a new event or its entries lives here, in
//! [`NewEvent::build`], [`NewEvent::lines_from`], and [`validate_entries`].

use dlctix::{
    EventLockingConditions,
    secp::{MaybeScalar, Point},
};
use nostr::{key::PublicKey as NostrPublicKey, nips::nip19::ToBech32};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use time::{Duration, OffsetDateTime, UtcOffset};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::{
    lines::{self, Line},
    scoring::{
        self, MAX_STREAK_ROUND_INTERVAL_SECS, MAX_STREAK_ROUNDS, MAX_STREAK_STRIKES,
        MIN_STREAK_ROUND_INTERVAL_SECS, MIN_STREAK_ROUNDS, Pick, ScoringRules, StreakConfig,
        StreakPickOutcome, StreakPrediction, StreakStanding,
    },
    signing::{EventNonce, SigningKey},
    sources::{OutcomeSource, ParRule, Reading, SourceError, Sources, noaa},
    statement::SignedStatement,
};

/// Entries an event may hold. Outcome enumeration grows as
/// `entries! / (entries - places)!`, so this and [`MAX_OUTCOMES`] bound the
/// work and storage one event can cost.
pub const MAX_ENTRIES: usize = 25;
pub const MAX_PLACES: usize = 5;
/// Announced outcomes per event (25 entries with 3 places is 13,801).
pub const MAX_OUTCOMES: usize = 20_000;
pub const MAX_LOCATIONS: usize = 50;
pub const MAX_LIST_LIMIT: usize = 100;
/// Participants can claim a refund this long after the signing date if the
/// oracle has not attested.
pub(crate) const EXPIRY_AFTER_SIGNING: Duration = Duration::DAY;

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CreateEvent {
    /// Client needs to provide a valid Uuidv7
    pub id: Uuid,
    #[serde(with = "time::serde::rfc3339")]
    /// Time at which the attestation will be added to the event, needs to be after the end observation date
    pub signing_date: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    /// Time when the weather observations start, must be before the end observation date
    pub start_observation_date: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    /// Time when the weather observations end; entries must be submitted before this time
    pub end_observation_date: OffsetDateTime,
    /// Data source to attest (see `GET /oracle/sources`); defaults to `noaa_weather`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Targets the event watches: NOAA station ids for `noaa_weather`
    #[serde(alias = "targets")]
    pub locations: Vec<String>,
    /// The number of picks each entry may make
    pub number_of_values_per_entry: usize,
    /// Total number of allowed entries into the event (at most 25)
    pub total_allowed_entries: usize,
    /// Number of ranks that win (1 to 5, fewer than the number of entries)
    pub number_of_places_win: usize,
    /// Metric ids to score, from the source's metric list. Defaults to the
    /// source's defaults (`temp_high`, `temp_low`, `wind_speed` for NOAA).
    #[serde(default, alias = "metrics", skip_serializing_if = "Option::is_none")]
    pub scoring_fields: Option<Vec<String>>,
    /// Keep the event off the oracle's events list and dashboard counts
    /// unless the reader asks to see unlisted events. It stays reachable by
    /// its id, on its own page and over the API. Defaults to `false`.
    #[serde(default)]
    pub unlisted: bool,
    /// How picks score. `lines` scores each target and metric against a
    /// line fitted on its recent forecast misses, copied into the event when
    /// it is created; every metric must support lines (`calibrated` in
    /// `GET /oracle/sources`) and have one. Defaults to `fixed`, each
    /// metric's Par rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scoring_rules: Option<ScoringRules>,
    /// Freeze this event's lines by copying them from an earlier event instead of the current fit,
    /// so several events created at different times score against the same lines. Needs `lines`
    /// scoring rules. The earlier event must be this coordinator's, use `lines` rules and the same
    /// source, and hold a line fitted on this event's window length for every target and metric
    /// this event scores; only those lines are copied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines_from_event: Option<Uuid>,
    /// Multi-round schedule and elimination settings. Required when `scoring_rules` is `streak`
    /// and forbidden for other scoring rules.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub streak: Option<StreakConfig>,
}

#[derive(Debug, thiserror::Error)]
pub enum EventRejection {
    #[error(
        "adjusted Showdown requires five stations, three to six metrics, and nine picks per entry"
    )]
    AdjustedFormat,
    #[error("event id {0} is not a UUIDv7")]
    NotUuidV7(Uuid),
    #[error("unknown source {0:?}; see GET /oracle/sources")]
    UnknownSource(String),
    #[error("observation start must be before its end, and the end no later than the signing date")]
    DatesOutOfOrder,
    /// The source cannot attest this window from whole periods (see
    /// [`OutcomeSource::check_window`]).
    #[error("{0}")]
    Window(String),
    #[error("signing date is outside the DLC expiry range")]
    ExpiryOutOfRange,
    #[error("total_allowed_entries must be between 2 and {MAX_ENTRIES}, requested {0}")]
    Entries(usize),
    #[error(
        "number_of_places_win must be between 1 and {MAX_PLACES} and fewer than the entries, requested {0}"
    )]
    Places(usize),
    #[error(
        "{entries} entries with {places} places produce too many outcomes (max {MAX_OUTCOMES})"
    )]
    TooManyOutcomes { entries: usize, places: usize },
    #[error("an event needs between 1 and {MAX_LOCATIONS} distinct locations")]
    Locations,
    #[error(transparent)]
    InvalidLocation(SourceError),
    #[error("scoring fields must be distinct metrics of the source, at least one")]
    ScoringFields,
    #[error("number_of_values_per_entry must be between 1 and {max}, requested {requested}")]
    ValuesPerEntry { requested: usize, max: usize },
    #[error("{0} cannot be scored against lines; use fixed scoring rules")]
    NotCalibrated(String),
    #[error("no line has been fitted yet for {0}; use fixed scoring rules or try later")]
    LinesUnavailable(String),
    /// The source has no baseline for these target and metric pairs, so the
    /// event could never be attested.
    #[error("no forecast baseline for {0}; choose other locations or scoring fields")]
    BaselineUnavailable(String),
    #[error("lines_from_event needs lines scoring rules")]
    LinesFromEventNeedsLines,
    #[error("lines_from_event {0} is not an event on this oracle")]
    LinesSourceEventNotFound(Uuid),
    #[error("lines_from_event {0} was created by another coordinator")]
    LinesSourceEventOtherCoordinator(Uuid),
    #[error("lines_from_event {0} does not use lines scoring rules")]
    LinesSourceEventNotLines(Uuid),
    #[error("lines_from_event {event} uses source {earlier:?}, not {requested:?}")]
    LinesSourceEventOtherSource {
        event: Uuid,
        earlier: String,
        requested: String,
    },
    #[error(
        "lines_from_event {event} has no line fitted on this event's window length for {missing}"
    )]
    LinesSourceEventMissingLines { event: Uuid, missing: String },
    #[error("streak scoring rules require a streak configuration")]
    StreakConfigRequired,
    #[error("streak configuration is only valid with streak scoring rules")]
    StreakConfigUnexpected,
    #[error("invalid streak configuration: {0}")]
    InvalidStreakConfig(String),
}

#[derive(Debug, thiserror::Error)]
pub enum EntryRejection {
    #[error("adjusted Showdown entry {0} must contain exactly nine picks")]
    AdjustedPickCount(Uuid),
    #[error("entry id {0} is not a UUIDv7")]
    NotUuidV7(Uuid),
    #[error("entry {entry} belongs to event {actual}, not {expected}")]
    WrongEvent {
        entry: Uuid,
        expected: Uuid,
        actual: Uuid,
    },
    #[error("entry id {0} appears more than once")]
    DuplicateEntry(Uuid),
    #[error("the event needs exactly {expected} entries, received {received}")]
    Count { expected: usize, received: usize },
    #[error("entries are only accepted before the observation window ends")]
    Closed,
    #[error("entries were already submitted for this event")]
    AlreadySubmitted,
    #[error("entry {0} must make between 1 and {1} picks")]
    PickCount(Uuid, usize),
    #[error("entry {0} must use exactly one of `picks` or `expected_observations`")]
    PickFormat(Uuid),
    #[error(
        "entry {entry} uses `expected_observations`, which only {} events accept",
        noaa::NOAA_WEATHER
    )]
    WeatherChoicesUnsupported { entry: Uuid },
    #[error("entry {entry} picks location {location:?}, which is not in the event")]
    UnknownLocation { entry: Uuid, location: String },
    #[error("entry {entry} picks {field}, which the event does not score")]
    UnscoredField { entry: Uuid, field: String },
    #[error("entry {entry} uses invalid prediction {prediction} for {field}")]
    InvalidPrediction {
        entry: Uuid,
        field: String,
        prediction: ValueOptions,
    },
    #[error("entry {entry} picks {field} at {location:?} twice")]
    DuplicatePick {
        entry: Uuid,
        location: String,
        field: String,
    },
    #[error("entry {0} must select exactly one captain pick for showdown scoring")]
    MissingCaptain(Uuid),
    #[error("entry {0} may select only one captain pick")]
    MultipleCaptains(Uuid),
    #[error("entry {0} cannot mark a captain pick under non-showdown scoring rules")]
    CaptainNotAllowed(Uuid),
    #[error("entry {entry} names captain {target}/{metric}, which is not one of its picks")]
    InvalidCaptain {
        entry: Uuid,
        target: String,
        metric: String,
    },
    #[error("entry {0} must mark captain on `picks` or `captain`, not both")]
    CaptainFormat(Uuid),
    #[error("streak entry {0} cannot use standard picks or captains")]
    StreakUpfrontPicksNotAllowed(Uuid),
    #[error("invalid or duplicate Round 1 choice for entry {0}")]
    InvalidOpeningPick(Uuid),
}

#[derive(Debug, thiserror::Error)]
pub enum StreakPickRejection {
    #[error("event {0} is not a streak event")]
    NotStreakEvent(Uuid),
    #[error("event {0} has already been finalized")]
    EventFinalized(Uuid),
    #[error("entries have not been registered yet for event {0}")]
    EntriesNotSubmitted(Uuid),
    #[error("round {round} does not exist for event {event}")]
    InvalidRound { event: Uuid, round: u32 },
    #[error("round {round} is not open for picks yet")]
    RoundNotOpen { round: u32 },
    #[error(
        "round {round} is locked; picks must be submitted before its observation window starts"
    )]
    RoundLocked { round: u32 },
    #[error("round {round} is already settled")]
    RoundSettled { round: u32 },
    #[error("entry {entry} is not registered in event {event}")]
    EntryNotFound { event: Uuid, entry: Uuid },
    #[error("entry {entry} is already eliminated")]
    EntryEliminated { entry: Uuid },
    #[error("target {location:?} is not part of this event")]
    UnknownLocation { location: String },
    #[error("metric {field:?} is not scored by this event")]
    UnscoredField { field: String },
}

/// A validated event with its announcement, ready to store.
#[derive(Debug, Clone)]
pub struct NewEvent {
    pub id: Uuid,
    pub source: String,
    pub signing_date: OffsetDateTime,
    pub start_observation_date: OffsetDateTime,
    pub end_observation_date: OffsetDateTime,
    pub locations: Vec<String>,
    pub metrics: Vec<String>,
    pub number_of_values_per_entry: usize,
    pub total_allowed_entries: usize,
    pub number_of_places_win: usize,
    pub nonce: EventNonce,
    pub event_announcement: EventLockingConditions,
    /// The coordinator's npub.
    pub coordinator_pubkey: String,
    pub unlisted: bool,
    pub scoring_rules: ScoringRules,
    /// One per location and metric for `lines` events, added by the oracle
    /// after [`NewEvent::build`]; empty for `fixed` events.
    pub lines: Vec<Line>,
    /// Present for `streak` events: multi-round schedule and elimination settings.
    pub streak: Option<StreakConfig>,
    /// Pre-computed round schedule for `streak` events; empty for other modes.
    pub rounds: Vec<StreakRoundRecord>,
}

impl NewEvent {
    /// Validates `event` for its source and computes its announcement: one
    /// locking point per ranking outcome plus the refund-all outcome, in
    /// the order the coordinator also generates. CPU-bound; call it off the
    /// async runtime.
    pub fn build(
        event: CreateEvent,
        sources: &Sources,
        key: &SigningKey,
        coordinator: NostrPublicKey,
    ) -> Result<Self, EventRejection> {
        if event.id.get_version_num() != 7 {
            return Err(EventRejection::NotUuidV7(event.id));
        }
        let source: &dyn OutcomeSource = match &event.source {
            Some(id) => sources
                .get(id)
                .ok_or_else(|| EventRejection::UnknownSource(id.clone()))?
                .as_ref(),
            None => sources.default_source().as_ref(),
        };
        if event.start_observation_date >= event.end_observation_date
            || event.end_observation_date > event.signing_date
        {
            return Err(EventRejection::DatesOutOfOrder);
        }
        let entries = event.total_allowed_entries;
        let places = event.number_of_places_win;
        if !(2..=MAX_ENTRIES).contains(&entries) {
            return Err(EventRejection::Entries(entries));
        }
        // Places equal to entries would collide with the refund-all outcome.
        if places == 0 || places > MAX_PLACES || places >= entries {
            return Err(EventRejection::Places(places));
        }
        if scoring::outcome_count(entries, places).is_none_or(|count| count > MAX_OUTCOMES) {
            return Err(EventRejection::TooManyOutcomes { entries, places });
        }
        let distinct_locations: HashSet<&String> = event.locations.iter().collect();
        if event.locations.is_empty()
            || event.locations.len() > MAX_LOCATIONS
            || distinct_locations.len() != event.locations.len()
        {
            return Err(EventRejection::Locations);
        }
        for location in &event.locations {
            source
                .validate_target(location)
                .map_err(EventRejection::InvalidLocation)?;
        }
        let metrics: Vec<String> = match event.scoring_fields {
            Some(fields) => fields,
            None => source
                .default_metrics()
                .iter()
                .map(|metric| (*metric).to_owned())
                .collect(),
        };
        let distinct_metrics: HashSet<&String> = metrics.iter().collect();
        if metrics.is_empty()
            || distinct_metrics.len() != metrics.len()
            || metrics.iter().any(|metric| source.metric(metric).is_none())
        {
            return Err(EventRejection::ScoringFields);
        }
        let scoring_rules = event.scoring_rules.unwrap_or_default();
        let start_utc = event.start_observation_date.to_offset(UtcOffset::UTC);
        let end_utc = event.end_observation_date.to_offset(UtcOffset::UTC);
        let (streak, rounds) = if scoring_rules.is_streak() {
            let config = event.streak.ok_or(EventRejection::StreakConfigRequired)?;
            if !(MIN_STREAK_ROUNDS..=MAX_STREAK_ROUNDS).contains(&config.total_rounds) {
                return Err(EventRejection::InvalidStreakConfig(format!(
                    "total_rounds must be between {MIN_STREAK_ROUNDS} and {MAX_STREAK_ROUNDS}, got {}",
                    config.total_rounds
                )));
            }
            if !(MIN_STREAK_ROUND_INTERVAL_SECS..=MAX_STREAK_ROUND_INTERVAL_SECS)
                .contains(&config.round_interval_secs)
            {
                return Err(EventRejection::InvalidStreakConfig(format!(
                    "round_interval_secs must be between {MIN_STREAK_ROUND_INTERVAL_SECS} and {MAX_STREAK_ROUND_INTERVAL_SECS}, got {}",
                    config.round_interval_secs
                )));
            }
            if config.observation_window_secs == 0
                || config.observation_window_secs > config.round_interval_secs
            {
                return Err(EventRejection::InvalidStreakConfig(
                    "observation_window_secs must be positive and no longer than round_interval_secs"
                        .into(),
                ));
            }
            if config.strikes_allowed > MAX_STREAK_STRIKES {
                return Err(EventRejection::InvalidStreakConfig(format!(
                    "strikes_allowed must be at most {MAX_STREAK_STRIKES}, got {}",
                    config.strikes_allowed
                )));
            }
            let expected_secs = i64::try_from(config.round_interval_secs)
                .ok()
                .and_then(|s| i64::from(config.total_rounds).checked_mul(s))
                .ok_or_else(|| {
                    EventRejection::InvalidStreakConfig("season duration overflows".into())
                })?;
            let actual_secs = (end_utc - start_utc).whole_seconds();
            if actual_secs != expected_secs || (end_utc - start_utc).subsec_nanoseconds() != 0 {
                return Err(EventRejection::InvalidStreakConfig(format!(
                    "end_observation_date - start_observation_date must equal total_rounds * round_interval_secs ({expected_secs}s), got {actual_secs}s"
                )));
            }
            if event.number_of_values_per_entry != 1 {
                return Err(EventRejection::InvalidStreakConfig(
                    "number_of_values_per_entry must be 1 for streak events".into(),
                ));
            }
            let rounds = build_streak_rounds(event.id, start_utc, config);
            // Validate round 1's observation window against source period rules.
            let first = &rounds[0];
            source
                .check_window(
                    crate::sources::ObservationWindow {
                        start: first.start_observation_date,
                        end: first.end_observation_date,
                    },
                    &metrics,
                )
                .map_err(EventRejection::Window)?;
            (Some(config), rounds)
        } else {
            if event.streak.is_some() {
                return Err(EventRejection::StreakConfigUnexpected);
            }
            source
                .check_window(
                    crate::sources::ObservationWindow {
                        start: event.start_observation_date,
                        end: event.end_observation_date,
                    },
                    &metrics,
                )
                .map_err(EventRejection::Window)?;
            (None, vec![])
        };
        if scoring_rules.uses_lines()
            && let Some(metric) = metrics.iter().find(|metric| {
                source.metric(metric).is_some_and(|metric| {
                    if scoring_rules.is_streak() {
                        !metric.calibrated
                    } else {
                        !metric.calibrated && metric.par != ParRule::Categorical
                    }
                })
            })
        {
            return Err(EventRejection::NotCalibrated(metric.clone()));
        }
        if event.lines_from_event.is_some() && !scoring_rules.uses_lines() {
            return Err(EventRejection::LinesFromEventNeedsLines);
        }
        if scoring_rules == ScoringRules::ShowdownAdjusted
            && (event.locations.len() != 5
                || !(3..=6).contains(&metrics.len())
                || event.number_of_values_per_entry != 9)
        {
            return Err(EventRejection::AdjustedFormat);
        }
        let max_values = event.locations.len() * metrics.len();
        if !(1..=max_values).contains(&event.number_of_values_per_entry) {
            return Err(EventRejection::ValuesPerEntry {
                requested: event.number_of_values_per_entry,
                max: max_values,
            });
        }
        let signing_date = event.signing_date.to_offset(UtcOffset::UTC);
        let expiry = u32::try_from(
            signing_date
                .checked_add(EXPIRY_AFTER_SIGNING)
                .ok_or(EventRejection::ExpiryOutOfRange)?
                .unix_timestamp(),
        )
        .map_err(|_| EventRejection::ExpiryOutOfRange)?;

        let nonce = key.new_event_nonce(event.id);
        let locking_points = scoring::ranking_outcomes(entries, places)
            .iter()
            .map(|winners| key.locking_point(nonce.point, &scoring::outcome_message(winners)))
            .collect();
        let Ok(coordinator_pubkey) = coordinator.to_bech32();
        Ok(Self {
            id: event.id,
            source: source.id().as_str().to_owned(),
            signing_date,
            start_observation_date: start_utc,
            end_observation_date: end_utc,
            locations: event.locations,
            metrics,
            number_of_values_per_entry: event.number_of_values_per_entry,
            total_allowed_entries: entries,
            number_of_places_win: places,
            nonce,
            event_announcement: EventLockingConditions {
                expiry: Some(expiry),
                locking_points,
            },
            coordinator_pubkey,
            unlisted: event.unlisted,
            scoring_rules,
            lines: vec![],
            streak,
            rounds,
        })
    }

    /// Copies of the lines `earlier` froze, for this event created with
    /// `lines_from_event` naming it: one per target and metric this event
    /// scores, fitted on `window_hours` windows, the length this event would
    /// use. `earlier` must be this coordinator's, on this source, with
    /// `lines` rules.
    pub fn lines_from(
        &self,
        earlier: &EventRecord,
        earlier_lines: &[Line],
        window_hours: Option<i64>,
        line_metrics: &[String],
    ) -> Result<Vec<Line>, EventRejection> {
        let event = earlier.id;
        if earlier.coordinator_pubkey != self.coordinator_pubkey {
            return Err(EventRejection::LinesSourceEventOtherCoordinator(event));
        }
        if !earlier.scoring_rules.uses_lines() {
            return Err(EventRejection::LinesSourceEventNotLines(event));
        }
        if earlier.source != self.source {
            return Err(EventRejection::LinesSourceEventOtherSource {
                event,
                earlier: earlier.source.clone(),
                requested: self.source.clone(),
            });
        }
        lines::copy_frozen(earlier_lines, window_hours, &self.locations, line_metrics).map_err(
            |missing| EventRejection::LinesSourceEventMissingLines {
                event,
                missing: missing.join(", "),
            },
        )
    }
}

/// A stored event without its (large) announcement.
#[derive(Debug, Clone, PartialEq)]
pub struct EventRecord {
    pub id: Uuid,
    pub source: String,
    pub signing_date: OffsetDateTime,
    pub start_observation_date: OffsetDateTime,
    pub end_observation_date: OffsetDateTime,
    pub locations: Vec<String>,
    pub metrics: Vec<String>,
    pub number_of_values_per_entry: usize,
    pub total_allowed_entries: usize,
    pub number_of_places_win: usize,
    pub nonce: EventNonce,
    pub coordinator_pubkey: String,
    pub attestation: Option<MaybeScalar>,
    pub total_entries: usize,
    pub unlisted: bool,
    pub scoring_rules: ScoringRules,
    /// When the oracle closed the event for having no entries at its
    /// signing date. Such an event is never attested.
    pub settled_without_entries_at: Option<OffsetDateTime>,
    /// Multi-round schedule and elimination settings for `streak` events.
    pub streak: Option<StreakConfig>,
}

impl EventRecord {
    pub fn status(&self, now: OffsetDateTime) -> EventStatus {
        if self.attestation.is_some() {
            EventStatus::Signed
        } else if now < self.start_observation_date {
            EventStatus::Live
        } else if now < self.end_observation_date {
            EventStatus::Running
        } else {
            EventStatus::Completed
        }
    }

    fn is_noaa(&self) -> bool {
        self.source == noaa::NOAA_WEATHER.as_str()
    }

    /// NOAA display rows; empty for other sources.
    fn weather(&self, readings: &[Reading]) -> Vec<Weather> {
        if self.is_noaa() {
            weather_from_readings(&self.locations, readings, self.start_observation_date)
        } else {
            vec![]
        }
    }

    pub fn into_event(
        self,
        now: OffsetDateTime,
        event_announcement: EventLockingConditions,
        entries: Vec<Entry>,
        readings: &[Reading],
        lines: Vec<Line>,
    ) -> Event {
        Event {
            id: self.id,
            status: self.status(now),
            weather: self.weather(readings),
            readings: readings.to_vec(),
            signing_date: self.signing_date,
            start_observation_date: self.start_observation_date,
            end_observation_date: self.end_observation_date,
            number_of_values_per_entry: wire_count(self.number_of_values_per_entry),
            total_allowed_entries: wire_count(self.total_allowed_entries),
            number_of_places_win: wire_count(self.number_of_places_win),
            entry_ids: entries.iter().map(|entry| entry.id).collect(),
            entries: entries.into_iter().map(WeatherEntry::from).collect(),
            nonce_point: self.nonce.point,
            event_announcement,
            attestation: self.attestation,
            coordinator_pubkey: self.coordinator_pubkey,
            scoring_fields: self.metrics,
            source: self.source,
            locations: self.locations,
            unlisted: self.unlisted,
            settlement_block: None,
            settled_without_entries_at: self.settled_without_entries_at,
            scoring_rules: self.scoring_rules,
            streak: self.streak,
            lines,
            statement: None,
        }
    }

    pub fn into_summary(self, now: OffsetDateTime, readings: &[Reading]) -> EventSummary {
        EventSummary {
            id: self.id,
            status: self.status(now),
            weather: self.weather(readings),
            readings: readings.to_vec(),
            signing_date: self.signing_date,
            start_observation_date: self.start_observation_date,
            end_observation_date: self.end_observation_date,
            number_of_values_per_entry: wire_count(self.number_of_values_per_entry),
            total_allowed_entries: wire_count(self.total_allowed_entries),
            total_entries: wire_count(self.total_entries),
            number_of_places_win: wire_count(self.number_of_places_win),
            attestation: self.attestation,
            nonce_point: self.nonce.point,
            scoring_fields: self.metrics,
            source: self.source,
            locations: self.locations,
            unlisted: self.unlisted,
            settlement_block: None,
            settled_without_entries_at: self.settled_without_entries_at,
            scoring_rules: self.scoring_rules,
            streak: self.streak,
        }
    }
}

/// Counts are bounded far below `i64::MAX` by validation.
fn wire_count(count: usize) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX)
}

/// A stored entry.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub id: Uuid,
    pub event_id: Uuid,
    pub picks: Vec<Pick>,
    pub score: Option<i64>,
    pub base_score: Option<i64>,
}

/// Checks a full set of entries against `event` and converts them to picks.
/// The coordinator submits every entry at once, before the window ends.
pub fn validate_entries(
    event: &EventRecord,
    entries: Vec<AddEventEntry>,
    now: OffsetDateTime,
) -> Result<Vec<Entry>, EntryRejection> {
    if now >= event.end_observation_date {
        return Err(EntryRejection::Closed);
    }
    if event.total_entries > 0 {
        return Err(EntryRejection::AlreadySubmitted);
    }
    if entries.len() != event.total_allowed_entries {
        return Err(EntryRejection::Count {
            expected: event.total_allowed_entries,
            received: entries.len(),
        });
    }
    let mut ids = HashSet::new();
    entries
        .into_iter()
        .map(|entry| {
            if entry.id.get_version_num() != 7 {
                return Err(EntryRejection::NotUuidV7(entry.id));
            }
            if entry.event_id != event.id {
                return Err(EntryRejection::WrongEvent {
                    entry: entry.id,
                    expected: event.id,
                    actual: entry.event_id,
                });
            }
            if !ids.insert(entry.id) {
                return Err(EntryRejection::DuplicateEntry(entry.id));
            }
            let picks = entry_picks(event, &entry)?;
            Ok(Entry {
                id: entry.id,
                event_id: entry.event_id,
                picks,
                score: None,
                base_score: None,
            })
        })
        .collect()
}

/// The entry's picks, from whichever form it used, checked against the
/// event: known targets, enabled metrics, no repeats, and a bounded count.
fn entry_picks(event: &EventRecord, entry: &AddEventEntry) -> Result<Vec<Pick>, EntryRejection> {
    if event.scoring_rules.is_streak() {
        if !entry.picks.is_empty()
            || !entry.expected_observations.is_empty()
            || entry.captain.is_some()
        {
            return Err(EntryRejection::StreakUpfrontPicksNotAllowed(entry.id));
        }
        return Ok(vec![]);
    }
    let mut picks: Vec<Pick> = match (
        entry.picks.is_empty(),
        entry.expected_observations.is_empty(),
    ) {
        (false, true) => entry.picks.clone(),
        (true, false) if event.is_noaa() => entry
            .expected_observations
            .iter()
            .flat_map(|choice| {
                choice.predictions().map(|(field, prediction)| Pick {
                    target: choice.stations.clone(),
                    metric: field.as_str().to_owned(),
                    prediction,
                    captain: false,
                })
            })
            .collect(),
        (true, false) => return Err(EntryRejection::WeatherChoicesUnsupported { entry: entry.id }),
        (true, true) => vec![],
        (false, false) => return Err(EntryRejection::PickFormat(entry.id)),
    };
    for (index, pick) in picks.iter().enumerate() {
        if !event.locations.contains(&pick.target) {
            return Err(EntryRejection::UnknownLocation {
                entry: entry.id,
                location: pick.target.clone(),
            });
        }
        if !event.metrics.contains(&pick.metric) {
            return Err(EntryRejection::UnscoredField {
                entry: entry.id,
                field: pick.metric.clone(),
            });
        }
        let is_categorical_metric = pick.metric == noaa::PRECIP_PHASE;
        if is_categorical_metric != pick.prediction.is_categorical() {
            return Err(EntryRejection::InvalidPrediction {
                entry: entry.id,
                field: pick.metric.clone(),
                prediction: pick.prediction,
            });
        }
        if picks[..index]
            .iter()
            .any(|earlier| earlier.target == pick.target && earlier.metric == pick.metric)
        {
            return Err(EntryRejection::DuplicatePick {
                entry: entry.id,
                location: pick.target.clone(),
                field: pick.metric.clone(),
            });
        }
    }
    if event.scoring_rules == ScoringRules::ShowdownAdjusted && picks.len() != 9 {
        return Err(EntryRejection::AdjustedPickCount(entry.id));
    }
    if picks.is_empty() || picks.len() > event.number_of_values_per_entry {
        return Err(EntryRejection::PickCount(
            entry.id,
            event.number_of_values_per_entry,
        ));
    }
    if let Some(captain) = &entry.captain {
        if picks.iter().any(|pick| pick.captain) {
            return Err(EntryRejection::CaptainFormat(entry.id));
        }
        let Some(matched) = picks
            .iter_mut()
            .find(|pick| pick.target == captain.target && pick.metric == captain.metric)
        else {
            return Err(EntryRejection::InvalidCaptain {
                entry: entry.id,
                target: captain.target.clone(),
                metric: captain.metric.clone(),
            });
        };
        matched.captain = true;
    }
    let captains = picks.iter().filter(|pick| pick.captain).count();
    match event.scoring_rules {
        ScoringRules::Showdown | ScoringRules::ShowdownAdjusted => match captains {
            0 => return Err(EntryRejection::MissingCaptain(entry.id)),
            1 => {}
            _ => return Err(EntryRejection::MultipleCaptains(entry.id)),
        },
        ScoringRules::Fixed | ScoringRules::Lines | ScoringRules::Streak => {
            if captains > 0 {
                return Err(EntryRejection::CaptainNotAllowed(entry.id));
            }
        }
    }
    Ok(picks)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, IntoParams)]
pub struct EventFilter {
    /// At most 100 events; defaults to 100.
    pub limit: Option<usize>,
    /// Comma separated event ids (at most 100).
    pub event_ids: Option<String>,
}

impl EventFilter {
    pub fn limit(&self) -> usize {
        self.limit
            .unwrap_or(MAX_LIST_LIMIT)
            .clamp(1, MAX_LIST_LIMIT)
    }

    /// Parsed ids; unparseable ids are an error rather than ignored.
    pub fn event_ids(&self) -> Result<Vec<Uuid>, uuid::Error> {
        self.event_ids
            .iter()
            .flat_map(|ids| ids.split(','))
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .take(MAX_LIST_LIMIT)
            .map(Uuid::parse_str)
            .collect()
    }
}

/// One page of the events list. The database applies every filter before
/// the limit, so older listed events are never crowded out by newer
/// unlisted ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventListQuery {
    pub status: Option<EventStatus>,
    pub include_unlisted: bool,
    /// Only events created before this one; ids grow with creation time.
    pub before: Option<Uuid>,
    pub limit: usize,
}

/// Events by status, counted with the same unlisted setting as the list.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EventCounts {
    pub live: usize,
    pub running: usize,
    /// Finished, unsigned and with entries: awaiting signature.
    pub completed: usize,
    /// Finished without entries; never attested, so on no status's list.
    pub without_entries: usize,
    pub signed: usize,
    /// Unlisted events, whether or not they are counted above.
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

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
pub enum EventStatus {
    /// Observation window has not started; entries can be added
    #[default]
    Live,
    /// Inside the observation window
    Running,
    /// Observation window has finished, not yet signed
    Completed,
    /// Signed by the oracle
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

impl std::fmt::Display for EventStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// [`SettlementBlock::code`] of an event that can never be attested: a
/// target and metric it scores has no baseline, and the baseline was fixed
/// when the window opened. The event is not read again and its contract
/// ends through its expiry.
pub const BASELINE_UNAVAILABLE: &str = "baseline_unavailable";

/// [`SettlementBlock::code`] of an event past its signing date that waits
/// for the first observation collection started after that date.
pub const AWAITING_COLLECTION: &str = "awaiting_collection";

/// A failed settlement or source check. The event is retried automatically,
/// except with the code `baseline_unavailable`, which is final. `message`
/// names the targets and metrics that hold it.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq)]
pub struct SettlementBlock {
    /// `baseline_unavailable`, `awaiting_collection`, `incomplete_readings`,
    /// `data_quality`, `source_unavailable` or `processing_failed`.
    pub code: String,
    pub message: String,
    #[serde(with = "time::serde::rfc3339")]
    pub checked_at: OffsetDateTime,
}

impl SettlementBlock {
    /// Whether nothing can lift this block before the event expires.
    pub fn is_final(&self) -> bool {
        self.code == BASELINE_UNAVAILABLE
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq)]
pub struct EventSummary {
    pub id: Uuid,
    #[serde(with = "time::serde::rfc3339")]
    pub signing_date: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub start_observation_date: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub end_observation_date: OffsetDateTime,
    /// NOAA observation stations used in this event
    pub locations: Vec<String>,
    pub number_of_values_per_entry: i64,
    pub status: EventStatus,
    pub total_allowed_entries: i64,
    pub total_entries: i64,
    pub number_of_places_win: i64,
    /// Data source the event attests to
    pub source: String,
    /// Metric ids the event scores
    pub scoring_fields: Vec<String>,
    /// Latest baseline and observed value per target and metric
    pub readings: Vec<Reading>,
    /// NOAA display rows (empty for other sources)
    pub weather: Vec<Weather>,
    /// Present once the oracle has attested the final result
    #[schema(value_type = Option<String>)]
    pub attestation: Option<MaybeScalar>,
    /// Public nonce point `R` the attestation is made with
    #[schema(value_type = String)]
    pub nonce_point: Point,
    /// Left off the oracle's events list unless asked for
    #[serde(default)]
    pub unlisted: bool,
    /// Latest persisted reason that unsigned settlement could not proceed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settlement_block: Option<SettlementBlock>,
    /// Set once the event reached its signing date without entries: it is
    /// finished, has no outcome, and `attestation` stays null
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "time::serde::rfc3339::option"
    )]
    pub settled_without_entries_at: Option<OffsetDateTime>,
    /// How picks score; the lines of a `lines` event are on the event itself
    #[serde(default)]
    pub scoring_rules: ScoringRules,
    /// Multi-round schedule and elimination settings for `streak` events
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub streak: Option<StreakConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq)]
pub struct Event {
    pub id: Uuid,
    #[serde(with = "time::serde::rfc3339")]
    /// Time at which the attestation will be added to the event
    pub signing_date: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub start_observation_date: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub end_observation_date: OffsetDateTime,
    /// NOAA observation stations used in this event
    pub locations: Vec<String>,
    pub number_of_values_per_entry: i64,
    pub status: EventStatus,
    pub total_allowed_entries: i64,
    pub entry_ids: Vec<Uuid>,
    pub number_of_places_win: i64,
    /// All entries, in id order; entry `i` is outcome index `i`
    pub entries: Vec<WeatherEntry>,
    /// Data source the event attests to
    pub source: String,
    /// Latest baseline and observed value per target and metric
    pub readings: Vec<Reading>,
    /// NOAA display rows (empty for other sources)
    pub weather: Vec<Weather>,
    /// Public nonce point `R`. Locking point `i` is
    /// `R + H(R, P, outcome_i)·P` for the oracle key `P`.
    #[schema(value_type = String)]
    pub nonce_point: Point,
    /// The outcomes the oracle will attest to
    #[schema(value_type = Object)]
    pub event_announcement: EventLockingConditions,
    /// Present once the oracle has attested the final result
    #[schema(value_type = Option<String>)]
    pub attestation: Option<MaybeScalar>,
    /// The coordinator's npub
    pub coordinator_pubkey: String,
    /// Metric ids the event scores
    pub scoring_fields: Vec<String>,
    /// Left off the oracle's events list unless asked for
    #[serde(default)]
    pub unlisted: bool,
    /// Latest persisted reason that unsigned settlement could not proceed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settlement_block: Option<SettlementBlock>,
    /// Set once the event reached its signing date without entries: it is
    /// finished, has no outcome, and `attestation` stays null
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "time::serde::rfc3339::option"
    )]
    pub settled_without_entries_at: Option<OffsetDateTime>,
    /// How picks score
    #[serde(default)]
    pub scoring_rules: ScoringRules,
    /// Multi-round schedule and elimination settings for `streak` events
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub streak: Option<StreakConfig>,
    /// For `lines` events, the line each location and metric scores
    /// against, fixed when the event was created
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lines: Vec<Line>,
    /// The oracle's signed statement of this event's outcomes and terms, once every entry is in.
    /// Lets a party that never saw the event check a contract built on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub statement: Option<SignedStatement>,
}

/// A stored round in a multi-round `streak` event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreakRoundRecord {
    pub event_id: Uuid,
    pub round_number: u32,
    pub open_at: OffsetDateTime,
    pub start_observation_date: OffsetDateTime,
    pub end_observation_date: OffsetDateTime,
    pub settled_at: Option<OffsetDateTime>,
}

impl StreakRoundRecord {
    pub fn status(&self, now: OffsetDateTime) -> StreakRoundStatus {
        if self.settled_at.is_some() {
            StreakRoundStatus::Settled
        } else if now < self.open_at {
            StreakRoundStatus::Upcoming
        } else if now < self.start_observation_date {
            StreakRoundStatus::Open
        } else {
            StreakRoundStatus::Locked
        }
    }
}

/// Computes the deterministic schedule of rounds for a Streak event.
///
/// Round `r` (`1..=total_rounds`) opens at `start + (r - 1) * round_interval`
/// and observes the final `observation_window_secs` of that interval:
/// `[start + r * round_interval - observation_window, start + r * round_interval]`.
pub fn build_streak_rounds(
    event_id: Uuid,
    start: OffsetDateTime,
    config: StreakConfig,
) -> Vec<StreakRoundRecord> {
    let interval = Duration::seconds(config.round_interval_secs as i64);
    let obs_len = Duration::seconds(config.observation_window_secs as i64);
    (1..=config.total_rounds)
        .map(|round_number| {
            let open_at = start + interval * (round_number - 1);
            let end_observation_date = start + interval * round_number;
            let start_observation_date = end_observation_date - obs_len;
            StreakRoundRecord {
                event_id,
                round_number,
                open_at,
                start_observation_date,
                end_observation_date,
                settled_at: None,
            }
        })
        .collect()
}

/// Lifecycle state of one Streak round.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum StreakRoundStatus {
    Upcoming,
    Open,
    Locked,
    Settled,
}

/// Request body for submitting or updating a single entry's pick in a Streak round.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SubmitStreakPick {
    pub entry_id: Uuid,
    pub target: String,
    pub metric: String,
    pub prediction: StreakPrediction,
}

/// Stored and returned view of one entry's pick in a Streak round.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct StreakRoundPick {
    pub round_number: u32,
    pub entry_id: Uuid,
    pub target: String,
    pub metric: String,
    pub prediction: StreakPrediction,
    #[serde(with = "time::serde::rfc3339")]
    pub submitted_at: OffsetDateTime,
    pub outcome: StreakPickOutcome,
    pub margin_tenths: u64,
}

/// Public view of one round in a Streak event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct StreakRoundView {
    pub round_number: u32,
    pub status: StreakRoundStatus,
    #[serde(with = "time::serde::rfc3339")]
    pub open_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub start_observation_date: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub end_observation_date: OffsetDateTime,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "time::serde::rfc3339::option"
    )]
    pub settled_at: Option<OffsetDateTime>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lines: Vec<Line>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub readings: Vec<Reading>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub picks: Vec<StreakRoundPick>,
}

/// Full multi-round state returned by `GET /oracle/events/{event_id}/rounds`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct EventRoundsResponse {
    pub event_id: Uuid,
    pub streak: StreakConfig,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_round: Option<u32>,
    pub standings: Vec<StreakStanding>,
    pub rounds: Vec<StreakRoundView>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
pub struct Weather {
    pub station_id: String,
    pub observed: Option<Observed>,
    pub forecasted: Forecasted,
}

/// Observed values over the event window, dated at the window start.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
pub struct Observed {
    #[serde(with = "time::serde::rfc3339")]
    pub date: OffsetDateTime,
    pub temp_low: i64,
    pub temp_high: i64,
    /// Knots
    pub wind_speed: Option<i64>,
}

/// The forecast baseline for the event window, dated at the window start.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
pub struct Forecasted {
    #[serde(with = "time::serde::rfc3339")]
    pub date: OffsetDateTime,
    pub temp_low: i64,
    pub temp_high: i64,
    /// Knots
    pub wind_speed: Option<i64>,
}

/// NOAA display rows from stored readings. A station appears once it has
/// both temperature baselines; observations once both temperatures exist.
fn weather_from_readings(
    locations: &[String],
    readings: &[Reading],
    date: OffsetDateTime,
) -> Vec<Weather> {
    let value = |station: &str, metric: &str, observed: bool| {
        readings
            .iter()
            .find(|reading| reading.target == station && reading.metric == metric)
            .and_then(|reading| {
                if observed {
                    reading.observed
                } else {
                    reading.baseline
                }
            })
            .map(|value| value.round() as i64)
    };
    locations
        .iter()
        .filter_map(|station| {
            let forecasted = Forecasted {
                date,
                temp_low: value(station, noaa::TEMP_LOW, false)?,
                temp_high: value(station, noaa::TEMP_HIGH, false)?,
                wind_speed: value(station, noaa::WIND_SPEED, false),
            };
            let observed = match (
                value(station, noaa::TEMP_LOW, true),
                value(station, noaa::TEMP_HIGH, true),
            ) {
                (Some(temp_low), Some(temp_high)) => Some(Observed {
                    date,
                    temp_low,
                    temp_high,
                    wind_speed: value(station, noaa::WIND_SPEED, true),
                }),
                _ => None,
            };
            Some(Weather {
                station_id: station.clone(),
                observed,
                forecasted,
            })
        })
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AddEventEntries {
    pub event_id: Uuid,
    pub entries: Vec<AddEventEntry>,
    /// Optional Round 1 choices, applied atomically with the Streak roster.
    /// Older clients submit their picks after kickoff.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub opening_picks: Vec<SubmitStreakPick>,
}

/// Identifies the entry's 2× Captain pick when submitting `expected_observations`.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
pub struct CaptainPick {
    pub target: String,
    pub metric: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct AddEventEntry {
    /// Client needs to provide a valid Uuidv7
    pub id: Uuid,
    pub event_id: Uuid,
    /// Predictions, for any source
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub picks: Vec<Pick>,
    /// NOAA-shaped predictions; use instead of `picks` for NOAA events
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expected_observations: Vec<WeatherChoices>,
    /// Optional 2× Captain pick reference (required under `showdown` when using
    /// `expected_observations`; omit if marking `captain: true` directly on `picks`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub captain: Option<CaptainPick>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
pub struct WeatherEntry {
    pub id: Uuid,
    pub event_id: Uuid,
    /// The entry's predictions
    pub picks: Vec<Pick>,
    /// The same predictions grouped by NOAA station (NOAA metrics only)
    pub expected_observations: Vec<WeatherChoices>,
    /// Present once the observation window has begun and the oracle scored it
    pub score: Option<i64>,
    pub base_score: Option<i64>,
}

impl From<Entry> for WeatherEntry {
    fn from(entry: Entry) -> Self {
        Self {
            id: entry.id,
            event_id: entry.event_id,
            expected_observations: WeatherChoices::from_picks(&entry.picks),
            picks: entry.picks,
            score: entry.score,
            base_score: entry.base_score,
        }
    }
}

/// Predictions for one NOAA station.
#[derive(Debug, Clone, Default, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
pub struct WeatherChoices {
    /// NOAA station id
    pub stations: String,
    pub temp_high: Option<ValueOptions>,
    pub temp_low: Option<ValueOptions>,
    pub wind_speed: Option<ValueOptions>,
    pub wind_direction: Option<ValueOptions>,
    pub rain_amt: Option<ValueOptions>,
    pub snow_amt: Option<ValueOptions>,
    pub humidity: Option<ValueOptions>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub precip_amt: Option<ValueOptions>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mix_amt: Option<ValueOptions>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub precip_phase: Option<ValueOptions>,
}

impl WeatherChoices {
    fn slot(&mut self, field: ScoringField) -> &mut Option<ValueOptions> {
        match field {
            ScoringField::TempHigh => &mut self.temp_high,
            ScoringField::TempLow => &mut self.temp_low,
            ScoringField::WindSpeed => &mut self.wind_speed,
            ScoringField::WindDirection => &mut self.wind_direction,
            ScoringField::RainAmt => &mut self.rain_amt,
            ScoringField::SnowAmt => &mut self.snow_amt,
            ScoringField::Humidity => &mut self.humidity,
            ScoringField::PrecipAmt => &mut self.precip_amt,
            ScoringField::MixAmt => &mut self.mix_amt,
            ScoringField::PrecipPhase => &mut self.precip_phase,
        }
    }

    /// The predictions made, one per field.
    pub fn predictions(&self) -> impl Iterator<Item = (ScoringField, ValueOptions)> + '_ {
        let mut choices = self.clone();
        ScoringField::ALL
            .into_iter()
            .filter_map(move |field| choices.slot(field).take().map(|choice| (field, choice)))
    }

    /// Groups picks by station, in first-seen order.
    pub fn from_picks(picks: &[Pick]) -> Vec<Self> {
        let mut choices: Vec<Self> = vec![];
        for pick in picks {
            let Some(field) = ScoringField::from_metric(&pick.metric) else {
                continue;
            };
            let index = match choices
                .iter()
                .position(|choice| choice.stations == pick.target)
            {
                Some(index) => index,
                None => {
                    choices.push(Self {
                        stations: pick.target.clone(),
                        ..Self::default()
                    });
                    choices.len() - 1
                }
            };
            *choices[index].slot(field) = Some(pick.prediction);
        }
        choices
    }
}

/// The NOAA metrics [`WeatherChoices`] can name. Ids match [`noaa`]'s.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, ToSchema, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ScoringField {
    TempHigh,
    TempLow,
    WindSpeed,
    WindDirection,
    RainAmt,
    SnowAmt,
    Humidity,
    PrecipAmt,
    MixAmt,
    PrecipPhase,
}

impl ScoringField {
    pub const ALL: [ScoringField; 10] = [
        Self::TempHigh,
        Self::TempLow,
        Self::WindSpeed,
        Self::WindDirection,
        Self::RainAmt,
        Self::SnowAmt,
        Self::Humidity,
        Self::PrecipAmt,
        Self::MixAmt,
        Self::PrecipPhase,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::TempHigh => noaa::TEMP_HIGH,
            Self::TempLow => noaa::TEMP_LOW,
            Self::WindSpeed => noaa::WIND_SPEED,
            Self::WindDirection => noaa::WIND_DIRECTION,
            Self::RainAmt => noaa::RAIN_AMT,
            Self::SnowAmt => noaa::SNOW_AMT,
            Self::Humidity => noaa::HUMIDITY,
            Self::PrecipAmt => noaa::PRECIP_AMT,
            Self::MixAmt => noaa::MIX_AMT,
            Self::PrecipPhase => noaa::PRECIP_PHASE,
        }
    }

    pub fn from_metric(metric: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|field| field.as_str() == metric)
    }
}

impl std::fmt::Display for ScoringField {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

pub use oracle_weather::scoring::ValueOptions;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::{Metric, ObservationWindow, ParRule, SourceId};
    use async_trait::async_trait;
    use std::sync::Arc;

    struct Stations;

    /// A non-weather source: tide gauges with one metric.
    struct Tides;

    #[async_trait]
    impl OutcomeSource for Tides {
        fn id(&self) -> SourceId {
            SourceId::new("tides")
        }
        fn metrics(&self) -> &'static [Metric] {
            &[Metric {
                id: "high_tide_ft",
                par: ParRule::Within(0.1),
                calibrated: false,
            }]
        }
        fn validate_target(&self, _target: &str) -> Result<(), SourceError> {
            Ok(())
        }
        async fn readings(
            &self,
            _window: ObservationWindow,
            _targets: &[String],
        ) -> Result<Vec<Reading>, SourceError> {
            Ok(vec![])
        }
    }

    fn sources() -> Sources {
        Sources::new(
            Arc::new(Stations),
            [Arc::new(Tides) as Arc<dyn OutcomeSource>],
        )
    }

    #[async_trait]
    impl OutcomeSource for Stations {
        fn id(&self) -> SourceId {
            noaa::NOAA_WEATHER
        }
        fn metrics(&self) -> &'static [Metric] {
            &[
                Metric {
                    id: noaa::TEMP_HIGH,
                    par: ParRule::Rounded,
                    calibrated: true,
                },
                Metric {
                    id: noaa::TEMP_LOW,
                    par: ParRule::Rounded,
                    calibrated: true,
                },
                Metric {
                    id: noaa::WIND_SPEED,
                    par: ParRule::Exact,
                    calibrated: true,
                },
            ]
        }
        fn validate_target(&self, target: &str) -> Result<(), SourceError> {
            if target.starts_with('K') {
                Ok(())
            } else {
                Err(SourceError::InvalidTarget {
                    target: target.into(),
                    reason: "not a station".into(),
                })
            }
        }
        async fn readings(
            &self,
            _window: ObservationWindow,
            _targets: &[String],
        ) -> Result<Vec<Reading>, SourceError> {
            Ok(vec![])
        }
    }

    fn key() -> (tempfile::TempDir, SigningKey) {
        let directory = tempfile::tempdir().unwrap();
        let key = SigningKey::load_or_create(&directory.path().join("oracle.pem")).unwrap();
        (directory, key)
    }

    fn event(entries: usize, places: usize) -> CreateEvent {
        let start = OffsetDateTime::now_utc();
        CreateEvent {
            id: Uuid::now_v7(),
            signing_date: start + Duration::hours(26),
            start_observation_date: start,
            end_observation_date: start + Duration::hours(24),
            locations: vec!["KORD".into(), "KSAW".into()],
            number_of_values_per_entry: 3,
            total_allowed_entries: entries,
            number_of_places_win: places,
            source: None,
            scoring_fields: None,
            unlisted: false,
            scoring_rules: None,
            lines_from_event: None,
            streak: None,
        }
    }

    fn build(event: CreateEvent) -> Result<NewEvent, EventRejection> {
        let (_directory, key) = key();
        NewEvent::build(
            event,
            &sources(),
            &key,
            nostr::key::Keys::generate().public_key(),
        )
    }

    fn record(new: NewEvent) -> EventRecord {
        EventRecord {
            id: new.id,
            source: new.source,
            signing_date: new.signing_date,
            start_observation_date: new.start_observation_date,
            end_observation_date: new.end_observation_date,
            locations: new.locations,
            metrics: new.metrics,
            number_of_values_per_entry: new.number_of_values_per_entry,
            total_allowed_entries: new.total_allowed_entries,
            number_of_places_win: new.number_of_places_win,
            nonce: new.nonce,
            coordinator_pubkey: new.coordinator_pubkey,
            attestation: None,
            total_entries: 0,
            unlisted: new.unlisted,
            scoring_rules: new.scoring_rules,
            settled_without_entries_at: None,
            streak: new.streak,
        }
    }

    #[test]
    fn announcement_commits_to_every_ranking_and_the_refund_outcome() {
        let created = build(event(3, 2)).unwrap();
        // 3 entries, 2 places: 3 * 2 orderings plus one refund-all outcome.
        assert_eq!(created.event_announcement.locking_points.len(), 7);
        assert_eq!(
            i64::from(created.event_announcement.expiry.unwrap()),
            (created.signing_date + Duration::DAY).unix_timestamp()
        );
        assert_eq!(created.signing_date.offset(), UtcOffset::UTC);
    }

    #[test]
    fn invalid_events_are_rejected() {
        let rejected = |change: fn(&mut CreateEvent)| {
            let mut candidate = event(3, 1);
            change(&mut candidate);
            build(candidate).unwrap_err()
        };
        assert!(matches!(
            rejected(|e| e.end_observation_date = e.start_observation_date),
            EventRejection::DatesOutOfOrder
        ));
        assert!(matches!(
            rejected(|e| e.signing_date = e.end_observation_date - Duration::hours(1)),
            EventRejection::DatesOutOfOrder
        ));
        assert!(matches!(
            rejected(|e| e.end_observation_date = e.start_observation_date + Duration::hours(23)),
            EventRejection::Window(_)
        ));
        assert!(
            build(event(3, 1)).is_ok(),
            "a 24-hour window is long enough"
        );
        assert!(matches!(
            rejected(|e| e.number_of_places_win = 3),
            EventRejection::Places(3)
        ));
        assert!(matches!(
            rejected(|e| e.number_of_places_win = 0),
            EventRejection::Places(0)
        ));
        assert!(matches!(
            rejected(|e| e.total_allowed_entries = 26),
            EventRejection::Entries(26)
        ));
        assert!(matches!(
            rejected(|e| {
                e.total_allowed_entries = 25;
                e.number_of_places_win = 5;
            }),
            EventRejection::TooManyOutcomes { .. }
        ));
        assert!(matches!(
            rejected(|e| e.locations = vec!["KORD".into(), "KORD".into()]),
            EventRejection::Locations
        ));
        assert!(matches!(
            rejected(|e| e.locations = vec!["bad".into()]),
            EventRejection::InvalidLocation(_)
        ));
        assert!(matches!(
            rejected(|e| e.scoring_fields = Some(vec![])),
            EventRejection::ScoringFields
        ));
        assert!(matches!(
            rejected(|e| e.scoring_fields = Some(vec!["humidity".into()])),
            EventRejection::ScoringFields
        ));
        assert!(matches!(
            rejected(|e| e.number_of_values_per_entry = 7),
            EventRejection::ValuesPerEntry { max: 6, .. }
        ));
        assert!(matches!(
            rejected(|e| e.id = Uuid::from_u128(0x1234)),
            EventRejection::NotUuidV7(_)
        ));
        assert!(matches!(
            rejected(|e| e.source = Some("space_weather".into())),
            EventRejection::UnknownSource(_)
        ));
        assert!(matches!(
            rejected(|e| e.lines_from_event = Some(Uuid::now_v7())),
            EventRejection::LinesFromEventNeedsLines
        ));
    }

    fn frozen_line(target: &str, metric: &str, window_hours: i64, lower: f64) -> Line {
        let fitted_at = OffsetDateTime::from_unix_timestamp(1_790_000_000).unwrap();
        Line {
            target: target.into(),
            metric: metric.into(),
            lower,
            upper: lower + 1.1,
            level: lines::LineLevel::Pooled,
            window_hours,
            windows: 61,
            over: 20,
            par: 21,
            under: 20,
            first_window: fitted_at - Duration::days(60),
            last_window: fitted_at - Duration::days(1),
            fitted_at,
        }
    }

    #[test]
    fn events_copy_only_the_lines_they_need_from_an_earlier_event() {
        let mut request = event(3, 1);
        request.scoring_rules = Some(ScoringRules::Lines);
        request.scoring_fields = Some(vec![noaa::TEMP_HIGH.into()]);
        request.number_of_values_per_entry = 1;
        // Each build signs as a new coordinator.
        let earlier = || record(build(request.clone()).unwrap());
        let new = build(CreateEvent {
            id: Uuid::now_v7(),
            lines_from_event: Some(earlier().id),
            ..request.clone()
        })
        .unwrap();
        let mine = |mut earlier: EventRecord| {
            earlier.coordinator_pubkey = new.coordinator_pubkey.clone();
            earlier
        };
        let kord = frozen_line("KORD", noaa::TEMP_HIGH, 24, 0.1 + 0.2);
        let ksaw = frozen_line("KSAW", noaa::TEMP_HIGH, 24, -1.0 / 3.0);
        let frozen = vec![
            kord.clone(),
            frozen_line("KORD", noaa::TEMP_LOW, 24, -2.5),
            ksaw.clone(),
        ];

        let copied = new
            .lines_from(&mine(earlier()), &frozen, Some(24), &new.metrics)
            .unwrap();
        assert_eq!(copied, vec![kord, ksaw], "temp_low is not scored");
        assert_eq!(copied[0].lower.to_bits(), (0.1 + 0.2_f64).to_bits());

        let missing = |result: Result<Vec<Line>, EventRejection>| match result {
            Err(EventRejection::LinesSourceEventMissingLines { missing, .. }) => missing,
            other => panic!("expected missing lines, got {other:?}"),
        };
        assert_eq!(
            missing(new.lines_from(&mine(earlier()), &frozen, Some(48), &new.metrics)),
            "KORD/temp_high, KSAW/temp_high",
            "lines of another window length do not count"
        );
        assert_eq!(
            missing(new.lines_from(&mine(earlier()), &frozen, None, &new.metrics)),
            "KORD/temp_high, KSAW/temp_high"
        );
        assert_eq!(
            missing(new.lines_from(&mine(earlier()), &frozen[..2], Some(24), &new.metrics)),
            "KSAW/temp_high"
        );

        assert!(matches!(
            new.lines_from(&earlier(), &frozen, Some(24), &new.metrics),
            Err(EventRejection::LinesSourceEventOtherCoordinator(_))
        ));
        let mut fixed = mine(earlier());
        fixed.scoring_rules = ScoringRules::Fixed;
        assert!(matches!(
            new.lines_from(&fixed, &frozen, Some(24), &new.metrics),
            Err(EventRejection::LinesSourceEventNotLines(_))
        ));
        let mut tides = mine(earlier());
        tides.source = "tides".into();
        assert!(matches!(
            new.lines_from(&tides, &frozen, Some(24), &new.metrics),
            Err(EventRejection::LinesSourceEventOtherSource { .. })
        ));
    }

    #[test]
    fn other_sources_use_the_same_contract_with_picks() {
        let mut tides = event(2, 1);
        tides.source = Some("tides".into());
        tides.locations = vec!["9414290".into()];
        tides.number_of_values_per_entry = 1;
        tides.start_observation_date += Duration::hours(1);
        tides.end_observation_date += Duration::hours(1);
        let created = build(tides).unwrap();
        assert_eq!(created.source, "tides");
        assert_eq!(
            created.metrics,
            vec!["high_tide_ft".to_string()],
            "source defaults"
        );
        let event = record(created);
        let pick = |prediction| AddEventEntry {
            id: Uuid::now_v7(),
            event_id: event.id,
            picks: vec![Pick {
                target: "9414290".into(),
                metric: "high_tide_ft".into(),
                prediction,
                captain: false,
            }],
            expected_observations: vec![],
            captain: None,
        };
        let now = OffsetDateTime::now_utc();
        let entries = validate_entries(
            &event,
            vec![pick(ValueOptions::Over), pick(ValueOptions::Par)],
            now,
        )
        .unwrap();
        assert_eq!(entries[1].picks[0].prediction, ValueOptions::Par);

        let weather_shaped = AddEventEntry {
            picks: vec![],
            expected_observations: vec![choice("9414290")],
            ..pick(ValueOptions::Par)
        };
        assert!(matches!(
            validate_entries(&event, vec![weather_shaped, pick(ValueOptions::Par)], now),
            Err(EntryRejection::WeatherChoicesUnsupported { .. })
        ));
        let both = AddEventEntry {
            expected_observations: vec![choice("9414290")],
            ..pick(ValueOptions::Par)
        };
        assert!(matches!(
            validate_entries(&event, vec![both, pick(ValueOptions::Par)], now),
            Err(EntryRejection::PickFormat(_))
        ));

        let wire = event.into_event(
            now,
            EventLockingConditions {
                locking_points: vec![],
                expiry: None,
            },
            entries,
            &[Reading {
                target: "9414290".into(),
                metric: "high_tide_ft".into(),
                baseline: Some(5.2),
                observed: None,
            }],
            vec![],
        );
        assert!(wire.weather.is_empty(), "weather rows are NOAA only");
        assert_eq!(wire.readings.len(), 1);
        assert_eq!(wire.entries[0].picks.len(), 1);
        assert!(wire.entries[0].expected_observations.is_empty());
    }

    #[test]
    fn noaa_entries_accept_picks_or_weather_choices() {
        let mut candidate = event(2, 1);
        candidate.start_observation_date += Duration::hours(1);
        candidate.end_observation_date += Duration::hours(1);
        let event = record(build(candidate).unwrap());
        let by_picks = AddEventEntry {
            id: Uuid::now_v7(),
            event_id: event.id,
            picks: vec![Pick {
                target: "KORD".into(),
                metric: noaa::TEMP_HIGH.into(),
                prediction: ValueOptions::Par,
                captain: false,
            }],
            expected_observations: vec![],
            captain: None,
        };
        let by_choices = entry(&event, vec![choice("KORD")]);
        let entries = validate_entries(
            &event,
            vec![by_picks, by_choices],
            OffsetDateTime::now_utc(),
        )
        .unwrap();
        assert_eq!(entries[0].picks, entries[1].picks);
    }

    #[test]
    fn showdown_entries_require_exactly_one_captain() {
        let mut candidate = event(2, 1);
        candidate.start_observation_date += Duration::hours(1);
        candidate.end_observation_date += Duration::hours(1);
        candidate.scoring_rules = Some(ScoringRules::Showdown);
        candidate.number_of_values_per_entry = 2;
        let event = record(build(candidate).unwrap());
        let now = OffsetDateTime::now_utc();

        let by_picks = AddEventEntry {
            id: Uuid::now_v7(),
            event_id: event.id,
            picks: vec![
                Pick {
                    target: "KORD".into(),
                    metric: noaa::TEMP_HIGH.into(),
                    prediction: ValueOptions::Par,
                    captain: true,
                },
                Pick {
                    target: "KSAW".into(),
                    metric: noaa::TEMP_HIGH.into(),
                    prediction: ValueOptions::Over,
                    captain: false,
                },
            ],
            expected_observations: vec![],
            captain: None,
        };
        let by_choices = AddEventEntry {
            captain: Some(CaptainPick {
                target: "KORD".into(),
                metric: noaa::TEMP_HIGH.into(),
            }),
            ..entry(
                &event,
                vec![
                    choice("KORD"),
                    WeatherChoices {
                        stations: "KSAW".into(),
                        temp_high: Some(ValueOptions::Over),
                        ..WeatherChoices::default()
                    },
                ],
            )
        };
        let accepted =
            validate_entries(&event, vec![by_picks.clone(), by_choices.clone()], now).unwrap();
        assert_eq!(accepted[0].picks, accepted[1].picks);
        assert!(accepted[0].picks[0].captain);
        assert!(!accepted[0].picks[1].captain);

        // Missing captain rejected on Showdown
        let missing = entry(&event, vec![choice("KORD")]);
        assert!(matches!(
            validate_entries(&event, vec![missing, by_choices.clone()], now),
            Err(EntryRejection::MissingCaptain(_))
        ));

        // Multiple captains rejected
        let mut double = by_picks.clone();
        double.picks[1].captain = true;
        assert!(matches!(
            validate_entries(&event, vec![double, by_choices.clone()], now),
            Err(EntryRejection::MultipleCaptains(_))
        ));

        // Captain pointing to unpicked target/metric rejected
        let mut bad_ref = by_choices.clone();
        bad_ref.captain = Some(CaptainPick {
            target: "KORD".into(),
            metric: noaa::WIND_SPEED.into(),
        });
        assert!(matches!(
            validate_entries(&event, vec![bad_ref, by_picks.clone()], now),
            Err(EntryRejection::InvalidCaptain { .. })
        ));

        // Captain forbidden on Lines/Fixed
        let mut lines_event = event.clone();
        lines_event.scoring_rules = ScoringRules::Lines;
        assert!(matches!(
            validate_entries(&lines_event, vec![by_picks, by_choices], now),
            Err(EntryRejection::CaptainNotAllowed(_))
        ));
    }

    fn entry(event: &EventRecord, choices: Vec<WeatherChoices>) -> AddEventEntry {
        AddEventEntry {
            id: Uuid::now_v7(),
            event_id: event.id,
            picks: vec![],
            expected_observations: choices,
            captain: None,
        }
    }

    fn choice(station: &str) -> WeatherChoices {
        WeatherChoices {
            stations: station.into(),
            temp_high: Some(ValueOptions::Par),
            ..WeatherChoices::default()
        }
    }

    #[test]
    fn entries_must_fit_the_event() {
        let mut candidate = event(2, 1);
        candidate.start_observation_date += Duration::hours(1);
        candidate.end_observation_date += Duration::hours(1);
        let event = record(build(candidate).unwrap());
        let now = OffsetDateTime::now_utc();
        let valid = || {
            vec![
                entry(&event, vec![choice("KORD")]),
                entry(&event, vec![choice("KSAW")]),
            ]
        };

        let accepted = validate_entries(&event, valid(), now).unwrap();
        assert_eq!(accepted[0].picks[0].metric, noaa::TEMP_HIGH);

        let rejected = |entries| validate_entries(&event, entries, now).unwrap_err();
        assert!(matches!(
            rejected(vec![entry(&event, vec![choice("KORD")])]),
            EntryRejection::Count { .. }
        ));
        assert!(matches!(
            rejected(vec![
                entry(&event, vec![choice("KORD")]),
                entry(&event, vec![choice("KMSP")])
            ]),
            EntryRejection::UnknownLocation { .. }
        ));
        let humidity = WeatherChoices {
            humidity: Some(ValueOptions::Over),
            ..choice("KORD")
        };
        assert!(matches!(
            rejected(vec![
                entry(&event, vec![humidity]),
                entry(&event, vec![choice("KORD")])
            ]),
            EntryRejection::UnscoredField { .. }
        ));
        assert!(matches!(
            rejected(vec![
                entry(&event, vec![choice("KORD"), choice("KORD")]),
                entry(&event, vec![choice("KORD")])
            ]),
            EntryRejection::DuplicatePick { .. }
        ));
        assert!(matches!(
            rejected(vec![
                entry(&event, vec![]),
                entry(&event, vec![choice("KORD")])
            ]),
            EntryRejection::PickCount(..)
        ));
        let first = entry(&event, vec![choice("KORD")]);
        assert!(matches!(
            rejected(vec![first.clone(), first]),
            EntryRejection::DuplicateEntry(_)
        ));
        assert!(matches!(
            validate_entries(&event, valid(), event.end_observation_date).unwrap_err(),
            EntryRejection::Closed
        ));
        let submitted = EventRecord {
            total_entries: 2,
            ..event.clone()
        };
        assert!(matches!(
            validate_entries(&submitted, valid(), now).unwrap_err(),
            EntryRejection::AlreadySubmitted
        ));
    }

    #[test]
    fn choices_round_trip_through_picks() {
        let choices = vec![
            WeatherChoices {
                wind_speed: Some(ValueOptions::Under),
                ..choice("KORD")
            },
            choice("KSAW"),
        ];
        let picks: Vec<Pick> = choices
            .iter()
            .flat_map(|choice| {
                choice.predictions().map(|(field, prediction)| Pick {
                    target: choice.stations.clone(),
                    metric: field.as_str().to_owned(),
                    prediction,
                    captain: false,
                })
            })
            .collect();
        assert_eq!(picks.len(), 3);
        assert_eq!(WeatherChoices::from_picks(&picks), choices);
    }

    #[test]
    fn events_are_listed_unless_created_unlisted() {
        let mut body = serde_json::to_value(event(3, 1)).unwrap();
        body.as_object_mut().unwrap().remove("unlisted");
        let old_client: CreateEvent = serde_json::from_value(body.clone()).unwrap();
        assert!(!record(build(old_client).unwrap()).unlisted);
        body["unlisted"] = true.into();
        let unlisted: CreateEvent = serde_json::from_value(body).unwrap();
        assert!(record(build(unlisted).unwrap()).unlisted);
    }

    #[test]
    fn status_follows_attestation_then_observation_window() {
        let event = record(build(event(3, 1)).unwrap());
        let start = event.start_observation_date;
        assert_eq!(event.status(start - Duration::SECOND), EventStatus::Live);
        assert_eq!(event.status(start), EventStatus::Running);
        assert_eq!(
            event.status(event.end_observation_date),
            EventStatus::Completed
        );
        let signed = EventRecord {
            attestation: Some(MaybeScalar::Zero),
            ..event
        };
        assert_eq!(signed.status(start), EventStatus::Signed);
    }

    #[test]
    fn stable_encodings() {
        assert_eq!(
            serde_json::to_string(&ScoringField::WindDirection).unwrap(),
            "\"wind_direction\""
        );
        assert_eq!(
            serde_json::to_string(&ValueOptions::Par).unwrap(),
            "\"Par\""
        );
        assert_eq!(
            serde_json::to_string(&EventStatus::Live).unwrap(),
            "\"Live\""
        );
        for field in ScoringField::ALL {
            assert_eq!(ScoringField::from_metric(field.as_str()), Some(field));
            assert_eq!(
                serde_json::to_string(&field).unwrap(),
                format!("\"{}\"", field.as_str())
            );
        }
        for option in [
            ValueOptions::Over,
            ValueOptions::Par,
            ValueOptions::Under,
            ValueOptions::Dry,
            ValueOptions::Rain,
            ValueOptions::Mix,
            ValueOptions::Snow,
        ] {
            assert_eq!(ValueOptions::from_storage(option.as_str()), Some(option));
        }
    }

    #[test]
    fn validates_categorical_vs_numeric_predictions() {
        let mut request = event(2, 1);
        let start = time::macros::datetime!(2030-01-15 00:00 UTC);
        request.start_observation_date = start;
        request.end_observation_date = start + Duration::hours(24);
        request.signing_date = request.end_observation_date + Duration::hours(2);
        request.number_of_values_per_entry = 2;
        let mut event = record(build(request).unwrap());
        event.metrics = vec![
            ScoringField::TempHigh.as_str().into(),
            ScoringField::PrecipPhase.as_str().into(),
        ];
        let now = event.start_observation_date - Duration::HOUR;

        let make_entry = |temp_pred: ValueOptions, phase_pred: ValueOptions| AddEventEntry {
            id: Uuid::now_v7(),
            event_id: event.id,
            picks: vec![
                Pick {
                    target: "KORD".into(),
                    metric: "temp_high".into(),
                    prediction: temp_pred,
                    captain: false,
                },
                Pick {
                    target: "KORD".into(),
                    metric: "precip_phase".into(),
                    prediction: phase_pred,
                    captain: false,
                },
            ],
            expected_observations: vec![],
            captain: None,
        };

        assert!(
            validate_entries(
                &event,
                vec![
                    make_entry(ValueOptions::Over, ValueOptions::Snow),
                    make_entry(ValueOptions::Par, ValueOptions::Mix),
                ],
                now,
            )
            .is_ok()
        );

        // Numeric pick on categorical metric is rejected.
        assert!(matches!(
            validate_entries(
                &event,
                vec![
                    make_entry(ValueOptions::Over, ValueOptions::Over),
                    make_entry(ValueOptions::Par, ValueOptions::Dry),
                ],
                now,
            ),
            Err(EntryRejection::InvalidPrediction { .. })
        ));

        // Categorical pick on numeric metric is rejected.
        assert!(matches!(
            validate_entries(
                &event,
                vec![
                    make_entry(ValueOptions::Rain, ValueOptions::Dry),
                    make_entry(ValueOptions::Par, ValueOptions::Snow),
                ],
                now,
            ),
            Err(EntryRejection::InvalidPrediction { .. })
        ));
    }

    #[test]
    fn event_build_boundaries_status_as_str_settlement_block_and_weather_from_readings() {
        // end_observation_date == signing_date is valid (kills > -> >=).
        let mut exact_dates = event(3, 1);
        exact_dates.signing_date = exact_dates.end_observation_date;
        assert!(build(exact_dates).is_ok());

        // Location count boundaries: MAX_LOCATIONS passes, MAX_LOCATIONS + 1 and empty fail.
        let stations = |count: usize| -> Vec<String> {
            (0..count)
                .map(|i| {
                    format!(
                        "KA{}{}",
                        (b'A' + (i / 26) as u8) as char,
                        (b'A' + (i % 26) as u8) as char
                    )
                })
                .collect()
        };
        let mut at_max = event(3, 1);
        at_max.locations = stations(MAX_LOCATIONS);
        assert!(build(at_max).is_ok());

        let mut over_max = event(3, 1);
        over_max.locations = stations(MAX_LOCATIONS + 1);
        assert!(matches!(build(over_max), Err(EventRejection::Locations)));

        let mut empty_locs = event(3, 1);
        empty_locs.locations = vec![];
        assert!(matches!(build(empty_locs), Err(EventRejection::Locations)));

        // EventStatus::as_str & Display.
        assert_eq!(EventStatus::Live.as_str(), "live");
        assert_eq!(EventStatus::Running.as_str(), "running");
        assert_eq!(EventStatus::Completed.as_str(), "completed");
        assert_eq!(EventStatus::Signed.as_str(), "signed");
        assert_eq!(EventStatus::Signed.to_string(), "signed");

        // SettlementBlock::is_final.
        let now = OffsetDateTime::now_utc();
        assert!(
            SettlementBlock {
                code: BASELINE_UNAVAILABLE.into(),
                message: "missing".into(),
                checked_at: now,
            }
            .is_final()
        );
        assert!(
            !SettlementBlock {
                code: AWAITING_COLLECTION.into(),
                message: "waiting".into(),
                checked_at: now,
            }
            .is_final()
        );

        // weather_from_readings builds Observed when both temp_low and temp_high are observed.
        let readings = vec![
            Reading {
                target: "KORD".into(),
                metric: noaa::TEMP_LOW.into(),
                baseline: Some(50.2),
                observed: Some(51.6),
            },
            Reading {
                target: "KORD".into(),
                metric: noaa::TEMP_HIGH.into(),
                baseline: Some(72.4),
                observed: Some(74.8),
            },
            Reading {
                target: "KORD".into(),
                metric: noaa::WIND_SPEED.into(),
                baseline: Some(10.0),
                observed: Some(12.2),
            },
        ];
        let weather = weather_from_readings(&["KORD".into()], &readings, now);
        assert_eq!(weather.len(), 1);
        assert_eq!(
            weather[0].observed,
            Some(Observed {
                date: now,
                temp_low: 52,
                temp_high: 75,
                wind_speed: Some(12),
            })
        );
    }

    #[test]
    fn showdown_lines_and_streak_accept_precip_and_reject_categorical_streak() {
        struct PrecipStations;

        #[async_trait]
        impl OutcomeSource for PrecipStations {
            fn id(&self) -> SourceId {
                noaa::NOAA_WEATHER
            }
            fn metrics(&self) -> &'static [Metric] {
                &[
                    Metric {
                        id: noaa::TEMP_HIGH,
                        par: ParRule::Rounded,
                        calibrated: true,
                    },
                    Metric {
                        id: noaa::PRECIP_AMT,
                        par: ParRule::Within(0.1),
                        calibrated: true,
                    },
                    Metric {
                        id: noaa::SNOW_AMT,
                        par: ParRule::Within(0.5),
                        calibrated: true,
                    },
                    Metric {
                        id: noaa::PRECIP_PHASE,
                        par: ParRule::Categorical,
                        calibrated: false,
                    },
                ]
            }
            fn validate_target(&self, _target: &str) -> Result<(), SourceError> {
                Ok(())
            }
            async fn readings(
                &self,
                _window: ObservationWindow,
                _targets: &[String],
            ) -> Result<Vec<Reading>, SourceError> {
                Ok(vec![])
            }
        }

        let sources = Sources::new(Arc::new(PrecipStations), []);
        let (_dir, signing_key) = key();
        let coord = nostr::key::Keys::generate().public_key();
        let build_precip = |req: CreateEvent| NewEvent::build(req, &sources, &signing_key, coord);

        let mut showdown = event(2, 1);
        showdown.scoring_rules = Some(ScoringRules::Showdown);
        showdown.scoring_fields = Some(vec![
            noaa::TEMP_HIGH.into(),
            noaa::PRECIP_AMT.into(),
            noaa::SNOW_AMT.into(),
            noaa::PRECIP_PHASE.into(),
        ]);
        showdown.number_of_values_per_entry = 4;
        assert!(build_precip(showdown.clone()).is_ok());

        let mut lines_ev = showdown.clone();
        lines_ev.scoring_rules = Some(ScoringRules::Lines);
        assert!(build_precip(lines_ev).is_ok());

        // Streak accepts numeric precip_amt, but rejects categorical precip_phase.
        let mut streak_ok = event(2, 1);
        streak_ok.scoring_rules = Some(ScoringRules::Streak);
        streak_ok.scoring_fields = Some(vec![noaa::TEMP_HIGH.into(), noaa::PRECIP_AMT.into()]);
        streak_ok.number_of_values_per_entry = 1;
        streak_ok.streak = Some(StreakConfig {
            total_rounds: 4,
            round_interval_secs: 24 * 60 * 60,
            observation_window_secs: 24 * 60 * 60,
            strikes_allowed: 1,
            pick_mode: crate::scoring::StreakPickMode::AvoidTail,
        });
        streak_ok.end_observation_date = streak_ok.start_observation_date + Duration::days(4);
        streak_ok.signing_date = streak_ok.end_observation_date + Duration::hours(2);
        assert!(build_precip(streak_ok.clone()).is_ok());

        let mut streak_phase = streak_ok;
        streak_phase.scoring_fields = Some(vec![noaa::TEMP_HIGH.into(), noaa::PRECIP_PHASE.into()]);
        assert!(matches!(
            build_precip(streak_phase),
            Err(EventRejection::NotCalibrated(ref m)) if m == noaa::PRECIP_PHASE
        ));
    }
}
