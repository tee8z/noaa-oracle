//! Oracle behaviour: event creation, entry intake, scoring, and
//! attestation. Persistence goes through [`Database`]; readings come from
//! the event's [`OutcomeSource`]; the key never leaves [`SigningKey`].

use base64::{Engine, engine::general_purpose};
use dlctix::secp::Point;
use log::{error, info, warn};
use nostr::{key::PublicKey as NostrPublicKey, nips::nip19::ToBech32};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};
use time::{Duration, OffsetDateTime};
use tokio::task::JoinError;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    database::{
        AwaitingAttestation, Database, EntryScore, SettlementOutcome, SubmitStreakPickOutcome,
        WriteError,
    },
    events::{
        AWAITING_COLLECTION, AddEventEntry, BASELINE_UNAVAILABLE, CreateEvent,
        EXPIRY_AFTER_SIGNING, EntryRejection, Event, EventCounts, EventFilter, EventListQuery,
        EventRecord, EventRejection, EventRoundsResponse, EventStatus, EventSummary, NewEvent,
        SettlementBlock, StreakPickRejection, StreakRoundPick, StreakRoundRecord, StreakRoundView,
        SubmitStreakPick, WeatherEntry, validate_entries,
    },
    lines::{self, Line, LinePair, LinePass, LineSettings},
    publication::{Publication, Stage},
    scoring::{self, NotUuidV7, PickRule, Scored, ScoringRules, StreakPickOutcome, StreakStanding},
    signing::{AttestError, KeyError, SigningKey},
    sources::{
        LineCuts, ObservationWindow, OutcomeSource, ParRule, PlannedBaseline, Reading, SourceError,
        Sources, noaa,
    },
    statement::Statement,
};

/// The current time. Injected so tests can move through an event's
/// lifecycle without sleeping.
pub type Clock = Arc<dyn Fn() -> OffsetDateTime + Send + Sync>;

pub fn system_clock() -> Clock {
    Arc::new(OffsetDateTime::now_utc)
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("event {0} not found")]
    EventNotFound(Uuid),
    #[error("entry {entry} not found for event {event}")]
    EntryNotFound { event: Uuid, entry: Uuid },
    #[error(transparent)]
    InvalidEvent(#[from] EventRejection),
    #[error(transparent)]
    InvalidEntries(#[from] EntryRejection),
    #[error(transparent)]
    InvalidStreakPick(#[from] StreakPickRejection),
    #[error("invalid event filter: {0}")]
    InvalidFilter(#[from] uuid::Error),
    #[error("event {0} belongs to another coordinator")]
    WrongCoordinator(Uuid),
    #[error("event {event} uses source {source_id:?}, which this oracle does not run")]
    UnknownSource { event: Uuid, source_id: String },
    #[error("failed to load the oracle key")]
    Key(#[from] KeyError),
    #[error("database was created with key {stored}, but the configured key is {configured}")]
    KeyMismatch { stored: String, configured: String },
    #[error("the nostr publishing key is the oracle signing key; use a separate key file")]
    SharedPublishingKey,
    #[error("failed to read events")]
    Read(#[source] Box<sqlx::Error>),
    #[error(transparent)]
    Write(#[from] WriteError),
    #[error("failed to read source data: {0}")]
    Source(#[from] SourceError),
    #[error("refused to attest event {event}")]
    Attest { event: Uuid, source: AttestError },
    #[error(transparent)]
    Score(#[from] NotUuidV7),
    #[error("background computation failed")]
    Task(#[from] JoinError),
}

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        Error::Read(Box::new(error))
    }
}

/// How long an unsigned event's provisional readings stay current. New
/// observations arrive hourly, so reading more often only costs CPU.
const PROVISIONAL_REFRESH: Duration = Duration::minutes(15);

/// How long an event waits after its first failed read. Each further
/// failure doubles the wait, up to [`LONGEST_RETRY`].
const FIRST_RETRY: Duration = Duration::minutes(15);

/// The longest wait between reads of an event that keeps failing. Well
/// inside the day an event has between its signing date and its expiry.
const LONGEST_RETRY: Duration = Duration::hours(6);

/// How long a collection run takes to ask its source for every target. A
/// run that started this long before a signing date can still hold a
/// request made after it, which is what settlement needs.
const COLLECTION_RUN: Duration = Duration::minutes(5);

/// How long after its signing date an event's missing observations are
/// expected to arrive with the next collection. Until then a settlement
/// check waits for a new collection instead of a timer; a gap that outlasts
/// it is retried with the growing wait.
const COLLECTION_SETTLING: Duration = Duration::hours(2);

/// Delay after a Streak round's observation window closes before strict
/// round settlement runs, giving NOAA METAR/MRMS collections time to arrive.
const STREAK_ROUND_SETTLE_DELAY: Duration = Duration::hours(2);

/// Delay for Streak rounds that include daily climate snowfall (`snow_amt`),
/// giving NWS CLI / RCC-ACIS publication time to arrive.
const STREAK_SNOW_SETTLE_DELAY: Duration = Duration::hours(6);

/// How long after a Streak round's observation window closes the oracle waits
/// for missing station observations before resolving unattestable picks as Push
/// so one sensor outage cannot stall a multi-month season.
const STREAK_ROUND_OUTAGE_GRACE: Duration = Duration::hours(12);

/// What one processing pass did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EtlSummary {
    /// Events whose processing failed; they are retried after a wait that
    /// grows with every failure.
    pub failed: usize,
    /// Events attested in this pass.
    pub attested: usize,
    /// Admitted events that reached expiry before finalization.
    pub expired: usize,
    /// Events read from their source in this pass, whatever came of it.
    pub refreshed: usize,
    /// Events left unread because their observation window has not started.
    pub skipped_live: usize,
    /// Events left unread because they wait out an earlier failure.
    pub skipped_backed_off: usize,
    /// Events left unread because their provisional readings are recent.
    pub skipped_fresh: usize,
    /// Events closed in this pass for having no entries at their signing date.
    pub settled_without_entries: usize,
    /// Events left unread because they can never be attested.
    pub skipped_unsettleable: usize,
    /// Events past their signing date left unread until a new observation
    /// collection is published.
    pub awaiting_collection: usize,
}

/// A failed read of an event, and how many in a row it makes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Failure {
    count: u32,
    at: OffsetDateTime,
    /// The published observations did not cover the window.
    coverage: bool,
    /// When the newest observation collection had started, if known.
    collection: Option<OffsetDateTime>,
}

impl Failure {
    /// When the event may be read again. `None` for a failure from before
    /// the signing date once that date has passed: the first settlement
    /// check is never delayed.
    fn next_attempt(&self, event: &EventRecord, now: OffsetDateTime) -> Option<OffsetDateTime> {
        let before_signing = self.at < event.signing_date && now >= event.signing_date;
        (!before_signing).then(|| self.at + retry_delay(self.count))
    }
}

/// The wait after `failures` failed reads in a row: 15 minutes, doubling
/// to 30 and 60, and so on up to [`LONGEST_RETRY`].
fn retry_delay(failures: u32) -> Duration {
    // Bounded so the multiplication cannot overflow.
    let doublings = failures.saturating_sub(1).min(16);
    (FIRST_RETRY * 2_i32.pow(doublings)).min(LONGEST_RETRY)
}

/// What a processing pass remembers about unsigned events between passes.
/// None of it is stored: a new process reads each event once more than it
/// had to, and takes a failing event's wait from its settlement block.
#[derive(Default)]
struct EtlMemory {
    /// When each event's readings were last refreshed.
    refreshed: HashMap<Uuid, OffsetDateTime>,
    /// Events whose latest read failed.
    failures: HashMap<Uuid, Failure>,
    /// When the newest published observation collection started, as the
    /// process last told the oracle. `None` when it never did: settlement
    /// checks then run on timers alone.
    collection: Option<OffsetDateTime>,
}

/// What a pass does with one unsigned event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// The observation window has not started: there is nothing to score.
    SkipLive,
    /// The signing date passed without entries: there is no outcome to sign.
    SettleWithoutEntries,
    /// An earlier read failed and its wait is not over.
    SkipBackedOff,
    /// The provisional readings are recent.
    SkipFresh,
    /// A scored baseline does not exist: no read can settle the event.
    SkipUnsettleable,
    /// The signing date passed and the observations that settle the event
    /// come with a collection that is not published yet.
    AwaitCollection,
    Read,
}

/// Decides from the event's status before anything is read from its
/// source. Settlement is never held back for fresh provisional readings.
fn next_step(
    event: &EventRecord,
    now: OffsetDateTime,
    refreshed: Option<OffsetDateTime>,
    failure: Option<Failure>,
) -> Step {
    if event.status(now) == EventStatus::Live {
        return Step::SkipLive;
    }
    let signing_due = signing_due(event, now);
    if signing_due && event.total_entries == 0 {
        return Step::SettleWithoutEntries;
    }
    let next_attempt = failure.and_then(|failure| failure.next_attempt(event, now));
    if next_attempt.is_some_and(|next_attempt| now < next_attempt) {
        return Step::SkipBackedOff;
    }
    if !signing_due && refreshed.is_some_and(|refreshed| now < refreshed + PROVISIONAL_REFRESH) {
        return Step::SkipFresh;
    }
    Step::Read
}

fn signing_due(event: &EventRecord, now: OffsetDateTime) -> bool {
    event.status(now) == EventStatus::Completed && now >= event.signing_date
}

/// [`next_step`] for an event whose settlement is due, given what is known
/// beyond its timers: whether its stored block is final, and when the newest
/// observation collection started.
///
/// Settlement needs a source request made after the signing date, so the
/// first check waits for a collection that can hold one, and a check that
/// found the observations short waits for the next collection. Both apply
/// for [`COLLECTION_SETTLING`] after the signing date and only while the
/// collection time is known; past that the timers of [`next_step`] decide.
fn settlement_step(
    event: &EventRecord,
    now: OffsetDateTime,
    refreshed: Option<OffsetDateTime>,
    failure: Option<Failure>,
    unsettleable: bool,
    collection: Option<OffsetDateTime>,
) -> Step {
    let step = next_step(event, now, refreshed, failure);
    if !signing_due(event, now) || event.total_entries == 0 {
        return step;
    }
    if unsettleable {
        return Step::SkipUnsettleable;
    }
    let (Some(collection), true) = (
        collection,
        now < event.signing_date.saturating_add(COLLECTION_SETTLING),
    ) else {
        return step;
    };
    // Failures from before the signing date say nothing about settlement.
    match failure.filter(|failure| failure.next_attempt(event, now).is_some()) {
        None if collection < event.signing_date.saturating_sub(COLLECTION_RUN) => {
            Step::AwaitCollection
        }
        None => step,
        Some(failure) if failure.coverage => {
            if failure.collection.is_none_or(|seen| collection > seen) {
                Step::Read
            } else {
                Step::AwaitCollection
            }
        }
        Some(_) => step,
    }
}

/// When a blocked event is read next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NextAttempt {
    At(OffsetDateTime),
    /// When the next observation collection is published.
    NextCollection,
    /// Never: the event cannot be attested and ends through its expiry.
    Never,
}

/// An event past its signing date that has entries and no attestation.
#[derive(Clone, Debug, PartialEq)]
pub struct OverdueEvent {
    pub id: Uuid,
    pub locations: Vec<String>,
    pub signing_date: OffsetDateTime,
    /// When its contract expires and the event can no longer be attested.
    pub expires_at: OffsetDateTime,
    pub total_entries: usize,
    /// Why the last check did not sign it, if a check has run.
    pub block: Option<SettlementBlock>,
    pub next_attempt: Option<NextAttempt>,
}

/// The `target/metric` pairs of `targets` and `metrics` that `planned` gives
/// no baseline, each with the source's reason. Nothing when the source
/// planned nothing: it cannot tell, and creation is not checked.
fn unplanned_baselines(
    targets: &[String],
    metrics: &[String],
    planned: &[PlannedBaseline],
) -> Vec<String> {
    if planned.is_empty() {
        return vec![];
    }
    let mut missing = vec![];
    for target in targets {
        for metric in metrics {
            let mut rows = planned
                .iter()
                .filter(|row| &row.target == target && &row.metric == metric);
            let row = rows.next().filter(|_| rows.next().is_none());
            if row.is_some_and(|row| row.reason.is_none() && row.value.is_some_and(f64::is_finite))
            {
                continue;
            }
            let reason = row
                .and_then(|row| row.reason.as_deref())
                .unwrap_or("the source has no forecast for it");
            missing.push(format!("{target}/{metric} ({reason})"));
        }
    }
    missing
}

pub struct Oracle {
    db: Database,
    sources: Sources,
    key: Arc<SigningKey>,
    clock: Clock,
    lines: LineSettings,
    etl: Mutex<EtlMemory>,
    /// Where announcements and attestations are queued for Nostr relays.
    publication: Option<Publication>,
}

impl Oracle {
    /// Loads (or creates) the signing key and checks it matches the key the
    /// database was created with.
    pub async fn new(
        db: Database,
        sources: Sources,
        private_key_file_path: &Path,
        clock: Clock,
    ) -> Result<Self, Error> {
        let path = private_key_file_path.to_owned();
        let key = tokio::task::spawn_blocking(move || SigningKey::load_or_create(&path)).await??;
        let oracle = Self {
            db,
            sources,
            key: Arc::new(key),
            clock,
            lines: LineSettings::default(),
            etl: Mutex::default(),
            publication: None,
        };
        oracle.check_stored_key().await?;
        Ok(oracle)
    }

    async fn check_stored_key(&self) -> Result<(), Error> {
        let own_key = self.key.x_only_public_key();
        match self.db.get_stored_public_key().await? {
            Some(stored) if stored != own_key => Err(Error::KeyMismatch {
                stored: stored.to_string(),
                configured: own_key.to_string(),
            }),
            Some(_) => Ok(()),
            None => Ok(self.db.add_oracle_metadata(own_key).await?),
        }
    }

    pub fn public_key(&self) -> Point {
        Point::from(self.key.public_key())
    }

    /// Compressed public key, base64 encoded.
    pub fn public_key_base64(&self) -> String {
        general_purpose::STANDARD.encode(self.public_key().serialize())
    }

    pub fn npub(&self) -> String {
        self.key.npub()
    }

    /// Queues announcements and attestations for Nostr relays from now on.
    /// Refuses a publishing key equal to the attestation key.
    pub fn with_publication(mut self, publication: Publication) -> Result<Self, Error> {
        if publication.public_key.to_bytes() == self.key.x_only_public_key().serialize() {
            return Err(Error::SharedPublishingKey);
        }
        self.publication = Some(publication);
        Ok(self)
    }

    pub fn publication(&self) -> Option<&Publication> {
        self.publication.as_ref()
    }

    /// Queues `stage` of `event_id` for each relay, when publishing is on.
    /// Runs after the event write commits and never fails the caller: a
    /// row that cannot be queued now is queued by the publisher's next
    /// sweep of recent events.
    async fn queue_publication(&self, event_id: Uuid, stage: Stage) {
        let Some(publication) = &self.publication else {
            return;
        };
        match self
            .db
            .queue_publication(
                event_id,
                stage,
                publication.relays.clone(),
                self.now().unix_timestamp(),
            )
            .await
        {
            Ok(()) => publication.wake.notify_one(),
            Err(error) => warn!(
                "event {event_id}: cannot queue its {} publication yet: {error}",
                stage.as_str()
            ),
        }
    }

    pub fn sources(&self) -> &Sources {
        &self.sources
    }

    /// One line pass for every source (see [`lines::run_pass`]). A failing
    /// source is logged and does not stop the others.
    pub async fn run_line_pass(&self) -> LinePass {
        let now = self.now();
        let mut total = LinePass::default();
        for source in self.sources.all() {
            match lines::run_pass(&self.db, source.as_ref(), &self.lines, now).await {
                Ok(pass) => {
                    total.windows += pass.windows;
                    total.pairs += pass.pairs;
                    total.lines += pass.lines;
                }
                Err(error) => warn!("line pass for {} failed: {error:#}", source.id()),
            }
        }
        total
    }

    /// The lines an event on `source` over `window` would copy if it were
    /// created now, or the target and metric pairs that have none.
    pub async fn current_lines(
        &self,
        source: &str,
        window: ObservationWindow,
        targets: &[String],
        metrics: &[String],
    ) -> Result<Result<Vec<Line>, Vec<String>>, Error> {
        let source_obj = self.sources.get(source);
        let line_metrics: Vec<String> = metrics
            .iter()
            .filter(|metric| {
                source_obj.is_none_or(|src| {
                    src.metric(metric)
                        .is_none_or(|m| m.par != ParRule::Categorical)
                })
            })
            .cloned()
            .collect();
        let fallback_tolerance = |metric: &str| {
            if !lines::is_zero_inflated_metric(metric) {
                return None;
            }
            match source_obj.and_then(|src| src.metric(metric)).map(|m| m.par) {
                Some(ParRule::Within(tol)) => Some(tol),
                _ => None,
            }
        };
        Ok(lines::current_with_fallbacks(
            &self.db,
            &self.lines,
            source,
            window,
            targets,
            &line_metrics,
            self.now(),
            fallback_tolerance,
        )
        .await?)
    }

    /// The forecast and observation of each past window that lines on `source`
    /// are fitted on, over the last [`lines::RECENT_HISTORY`]. Uses the fitted
    /// length nearest `window`.
    pub async fn line_history(
        &self,
        source: &str,
        window: ObservationWindow,
        targets: &[String],
        metrics: &[String],
    ) -> Result<Vec<LinePair>, Error> {
        let Some(hours) = self.lines.window_hours_for(window.end - window.start) else {
            return Ok(vec![]);
        };
        let since = lines::utc_midnight(self.now()) - lines::RECENT_HISTORY;
        Ok(self
            .db
            .target_line_pairs(source, hours, targets, metrics, since)
            .await?)
    }

    /// The lines `earlier` froze that `new_event`, created with
    /// `lines_from_event`, copies instead of the current fit (see
    /// [`NewEvent::lines_from`]).
    async fn lines_from_event(
        &self,
        new_event: &NewEvent,
        earlier: Uuid,
        window: ObservationWindow,
    ) -> Result<Vec<Line>, Error> {
        let record = self
            .db
            .get_event(earlier)
            .await?
            .ok_or(EventRejection::LinesSourceEventNotFound(earlier))?;
        let frozen = self
            .db
            .event_lines(&[earlier])
            .await?
            .remove(&earlier)
            .unwrap_or_default();
        let window_hours = self.lines.window_hours_for(window.end - window.start);
        let source_obj = self.sources.get(&new_event.source);
        let line_metrics: Vec<String> = new_event
            .metrics
            .iter()
            .filter(|metric| {
                source_obj.is_none_or(|src| {
                    src.metric(metric)
                        .is_none_or(|m| m.par != ParRule::Categorical)
                })
            })
            .cloned()
            .collect();
        Ok(new_event.lines_from(&record, &frozen, window_hours, &line_metrics)?)
    }

    /// The oracle's current time.
    pub fn now(&self) -> OffsetDateTime {
        (self.clock)()
    }

    fn source_for(&self, event: &EventRecord) -> Result<&Arc<dyn OutcomeSource>, Error> {
        self.sources
            .get(&event.source)
            .ok_or_else(|| Error::UnknownSource {
                event: event.id,
                source_id: event.source.clone(),
            })
    }

    pub async fn list_events(&self, filter: EventFilter) -> Result<Vec<EventSummary>, Error> {
        let records = self
            .db
            .list_events(&filter.event_ids()?, filter.limit())
            .await?;
        let ids: Vec<Uuid> = records.iter().map(|record| record.id).collect();
        let mut readings = self.db.readings(&ids).await?;
        let mut blocks = self.db.settlement_blocks(&ids).await?;
        let now = self.now();
        Ok(records
            .into_iter()
            .map(|record| {
                let readings = readings.remove(&record.id).unwrap_or_default();
                let block = blocks.remove(&record.id);
                let mut summary = record.into_summary(now, &readings);
                summary.settlement_block = block;
                summary
            })
            .collect())
    }

    /// One page of the UI's events list. Rows carry no weather readings;
    /// the list does not show them.
    pub async fn event_page(&self, query: &EventListQuery) -> Result<Vec<EventSummary>, Error> {
        let now = self.now();
        let records = self.db.event_page(query, now).await?;
        let ids = records.iter().map(|record| record.id).collect::<Vec<_>>();
        let mut blocks = self.db.settlement_blocks(&ids).await?;
        Ok(records
            .into_iter()
            .map(|record| {
                let block = blocks.remove(&record.id);
                let mut summary = record.into_summary(now, &[]);
                summary.settlement_block = block;
                summary
            })
            .collect())
    }

    /// Events by status, counted like [`Self::event_page`] lists them.
    pub async fn event_counts(&self, include_unlisted: bool) -> Result<EventCounts, Error> {
        Ok(self.db.event_counts(include_unlisted, self.now()).await?)
    }

    /// Events past their observation window that still wait for an
    /// attestation.
    pub async fn awaiting_attestation(&self) -> Result<AwaitingAttestation, Error> {
        Ok(self.db.awaiting_attestation(self.now()).await?)
    }

    pub async fn get_event(&self, id: Uuid) -> Result<Event, Error> {
        let record = self
            .db
            .get_event(id)
            .await?
            .ok_or(Error::EventNotFound(id))?;
        let announcement = self
            .db
            .event_announcement(id)
            .await?
            .ok_or(Error::EventNotFound(id))?;
        let entries = self.db.event_entries(id).await?;
        let readings = self
            .db
            .readings(&[id])
            .await?
            .remove(&id)
            .unwrap_or_default();
        let block = self.db.settlement_blocks(&[id]).await?.remove(&id);
        let lines = self
            .db
            .event_lines(&[id])
            .await?
            .remove(&id)
            .unwrap_or_default();
        let mut event = record.into_event(self.now(), announcement, entries, &readings, lines);
        event.settlement_block = block;
        event.statement =
            Statement::for_event(&event).map(|statement| self.key.sign_statement(statement));
        Ok(event)
    }

    pub async fn create_event(
        &self,
        coordinator: NostrPublicKey,
        event: CreateEvent,
    ) -> Result<Event, Error> {
        let sources = self.sources.clone();
        let key = self.key.clone();
        let lines_from_event = event.lines_from_event;
        // Building the announcement is bounded (MAX_OUTCOMES) but CPU heavy.
        let mut new_event = tokio::task::spawn_blocking(move || {
            NewEvent::build(event, &sources, &key, coordinator)
        })
        .await??;
        if new_event.scoring_rules.uses_lines() {
            let window = if let Some(first_round) = new_event.rounds.first() {
                ObservationWindow {
                    start: first_round.start_observation_date,
                    end: first_round.end_observation_date,
                }
            } else {
                ObservationWindow {
                    start: new_event.start_observation_date,
                    end: new_event.end_observation_date,
                }
            };
            new_event.lines = match lines_from_event {
                Some(earlier) => self.lines_from_event(&new_event, earlier, window).await?,
                None => self
                    .current_lines(
                        &new_event.source,
                        window,
                        &new_event.locations,
                        &new_event.metrics,
                    )
                    .await?
                    .map_err(|missing| EventRejection::LinesUnavailable(missing.join(", ")))?,
            };
        }
        if !new_event.scoring_rules.is_streak() {
            self.require_baselines(&new_event).await?;
        }
        self.db.add_event(&new_event).await?;
        info!(
            "created event {} for {} with {} outcomes",
            new_event.id,
            new_event.coordinator_pubkey,
            new_event.event_announcement.locking_points.len()
        );
        self.queue_publication(new_event.id, Stage::Announced).await;
        self.get_event(new_event.id).await
    }

    /// Refuses an event when its source has no baseline for a target and
    /// metric it scores. Such an event could collect entries and then never
    /// be attested, leaving its contract to run out.
    async fn require_baselines(&self, new_event: &NewEvent) -> Result<(), Error> {
        let source = self
            .sources
            .get(&new_event.source)
            .ok_or_else(|| Error::UnknownSource {
                event: new_event.id,
                source_id: new_event.source.clone(),
            })?;
        let window = ObservationWindow {
            start: new_event.start_observation_date,
            end: new_event.end_observation_date,
        };
        let planned = source
            .planned_baselines(window, &new_event.locations)
            .await?;
        let missing = unplanned_baselines(&new_event.locations, &new_event.metrics, &planned);
        if missing.is_empty() {
            Ok(())
        } else {
            Err(EventRejection::BaselineUnavailable(missing.join(", ")).into())
        }
    }

    pub async fn add_event_entries(
        &self,
        coordinator: NostrPublicKey,
        event_id: Uuid,
        entries: Vec<AddEventEntry>,
    ) -> Result<Vec<WeatherEntry>, Error> {
        self.register_entries(coordinator, event_id, entries, vec![])
            .await
    }

    pub(crate) async fn register_entries(
        &self,
        coordinator: NostrPublicKey,
        event_id: Uuid,
        entries: Vec<AddEventEntry>,
        opening_picks: Vec<SubmitStreakPick>,
    ) -> Result<Vec<WeatherEntry>, Error> {
        let event = self
            .db
            .get_event(event_id)
            .await?
            .ok_or(Error::EventNotFound(event_id))?;
        let Ok(coordinator) = coordinator.to_bech32();
        if event.coordinator_pubkey != coordinator {
            return Err(Error::WrongCoordinator(event_id));
        }
        let entries = validate_entries(&event, entries, self.now())?;
        let mut picked = HashSet::new();
        for pick in &opening_picks {
            if !event.scoring_rules.is_streak()
                || !picked.insert(pick.entry_id)
                || !entries.iter().any(|entry| entry.id == pick.entry_id)
                || !event.locations.contains(&pick.target)
                || !event.metrics.contains(&pick.metric)
            {
                return Err(EntryRejection::InvalidOpeningPick(pick.entry_id).into());
            }
        }
        match self
            .db
            .submit_event_entries(
                event_id,
                coordinator,
                entries.clone(),
                opening_picks,
                self.clock.clone(),
            )
            .await?
        {
            crate::database::SubmitEntriesOutcome::Added => {
                Ok(entries.into_iter().map(WeatherEntry::from).collect())
            }
            crate::database::SubmitEntriesOutcome::AlreadySubmitted => {
                Err(EntryRejection::AlreadySubmitted.into())
            }
            crate::database::SubmitEntriesOutcome::EventNotFound => {
                Err(Error::EventNotFound(event_id))
            }
            crate::database::SubmitEntriesOutcome::WrongCoordinator => {
                Err(Error::WrongCoordinator(event_id))
            }
            crate::database::SubmitEntriesOutcome::Closed => Err(EntryRejection::Closed.into()),
        }
    }

    pub async fn get_event_entry(
        &self,
        event_id: Uuid,
        entry_id: Uuid,
    ) -> Result<WeatherEntry, Error> {
        self.db
            .event_entry(event_id, entry_id)
            .await?
            .map(WeatherEntry::from)
            .ok_or(Error::EntryNotFound {
                event: event_id,
                entry: entry_id,
            })
    }

    /// Returns the full multi-round schedule, frozen per-round lines, picks,
    /// readings, and player standings for a Streak event.
    pub async fn get_event_rounds(&self, event_id: Uuid) -> Result<EventRoundsResponse, Error> {
        self.get_event_rounds_for(event_id, None).await
    }

    pub(crate) async fn get_event_rounds_for(
        &self,
        event_id: Uuid,
        viewer: Option<NostrPublicKey>,
    ) -> Result<EventRoundsResponse, Error> {
        let event = self
            .db
            .get_event(event_id)
            .await?
            .ok_or(Error::EventNotFound(event_id))?;
        let Some(streak) = event.streak else {
            return Err(StreakPickRejection::NotStreakEvent(event_id).into());
        };
        let now = self.now();
        let rounds = self.db.event_rounds(event_id).await?;
        let mut lines_by_round = self.db.round_lines(event_id).await?;
        // Lazily freeze lines for the currently open round if ETL has not yet opened it.
        for round in &rounds {
            if round.settled_at.is_none()
                && now >= round.open_at
                && !lines_by_round.contains_key(&round.round_number)
            {
                let frozen = self
                    .freeze_round_lines(&event, round, &lines_by_round)
                    .await?;
                if !frozen.is_empty() {
                    lines_by_round.insert(round.round_number, frozen);
                }
            }
        }
        let owner = viewer.is_some_and(|key| {
            let Ok(npub) = key.to_bech32();
            npub == event.coordinator_pubkey
        });
        let mut picks_by_round = self.db.round_picks(event_id).await?;
        if !owner {
            for round in &rounds {
                if now < round.start_observation_date {
                    picks_by_round.remove(&round.round_number);
                }
            }
        }
        let mut readings_by_round = self.db.round_readings(event_id).await?;
        let standings = self.db.streak_standings(event_id).await?;
        let current_round = if event.attestation.is_some() {
            None
        } else {
            rounds
                .iter()
                .find(|r| r.settled_at.is_none())
                .map(|r| r.round_number)
        };
        let round_views = rounds
            .into_iter()
            .map(|r| StreakRoundView {
                round_number: r.round_number,
                status: r.status(now),
                open_at: r.open_at,
                start_observation_date: r.start_observation_date,
                end_observation_date: r.end_observation_date,
                settled_at: r.settled_at,
                lines: lines_by_round.remove(&r.round_number).unwrap_or_default(),
                readings: readings_by_round
                    .remove(&r.round_number)
                    .unwrap_or_default(),
                picks: picks_by_round.remove(&r.round_number).unwrap_or_default(),
            })
            .collect();
        Ok(EventRoundsResponse {
            event_id,
            streak,
            current_round,
            standings,
            rounds: round_views,
        })
    }

    /// Submits or updates one entry's weekly pick for `round_number` of a Streak event.
    pub async fn submit_streak_pick(
        &self,
        coordinator: NostrPublicKey,
        event_id: Uuid,
        round_number: u32,
        pick: SubmitStreakPick,
    ) -> Result<StreakRoundPick, Error> {
        let Ok(coordinator) = coordinator.to_bech32();
        let entry_id = pick.entry_id;
        let target = pick.target.clone();
        let metric = pick.metric.clone();
        // Ensure lines are frozen for this round before accepting picks.
        if let Some(event) = self.db.get_event(event_id).await?
            && event.scoring_rules.is_streak()
            && event.coordinator_pubkey == coordinator
        {
            let rounds = self.db.event_rounds(event_id).await?;
            let lines_by_round = self.db.round_lines(event_id).await?;
            if let Some(round) = rounds.iter().find(|r| r.round_number == round_number)
                && self.now() >= round.open_at
                && !lines_by_round.contains_key(&round_number)
            {
                let _ = self
                    .freeze_round_lines(&event, round, &lines_by_round)
                    .await;
            }
        }
        match self
            .db
            .submit_streak_pick(
                event_id,
                round_number,
                coordinator,
                pick,
                self.clock.clone(),
            )
            .await?
        {
            SubmitStreakPickOutcome::Saved(saved) => Ok(saved),
            SubmitStreakPickOutcome::EventNotFound => Err(Error::EventNotFound(event_id)),
            SubmitStreakPickOutcome::WrongCoordinator => Err(Error::WrongCoordinator(event_id)),
            SubmitStreakPickOutcome::NotStreakEvent => {
                Err(StreakPickRejection::NotStreakEvent(event_id).into())
            }
            SubmitStreakPickOutcome::EventFinalized => {
                Err(StreakPickRejection::EventFinalized(event_id).into())
            }
            SubmitStreakPickOutcome::EntriesNotSubmitted => {
                Err(StreakPickRejection::EntriesNotSubmitted(event_id).into())
            }
            SubmitStreakPickOutcome::InvalidRound => Err(StreakPickRejection::InvalidRound {
                event: event_id,
                round: round_number,
            }
            .into()),
            SubmitStreakPickOutcome::RoundNotOpen => Err(StreakPickRejection::RoundNotOpen {
                round: round_number,
            }
            .into()),
            SubmitStreakPickOutcome::RoundLocked => Err(StreakPickRejection::RoundLocked {
                round: round_number,
            }
            .into()),
            SubmitStreakPickOutcome::RoundSettled => Err(StreakPickRejection::RoundSettled {
                round: round_number,
            }
            .into()),
            SubmitStreakPickOutcome::EntryNotFound => Err(StreakPickRejection::EntryNotFound {
                event: event_id,
                entry: entry_id,
            }
            .into()),
            SubmitStreakPickOutcome::EntryEliminated => {
                Err(StreakPickRejection::EntryEliminated { entry: entry_id }.into())
            }
            SubmitStreakPickOutcome::UnknownLocation => {
                Err(StreakPickRejection::UnknownLocation { location: target }.into())
            }
            SubmitStreakPickOutcome::UnscoredField => {
                Err(StreakPickRejection::UnscoredField { field: metric }.into())
            }
        }
    }

    async fn freeze_round_lines(
        &self,
        event: &EventRecord,
        round: &StreakRoundRecord,
        existing: &HashMap<u32, Vec<Line>>,
    ) -> Result<Vec<Line>, Error> {
        let window = ObservationWindow {
            start: round.start_observation_date,
            end: round.end_observation_date,
        };
        let fallback_lines: Vec<Line> = if round.round_number > 1
            && let Some(prev) = existing.get(&(round.round_number - 1))
        {
            prev.clone()
        } else {
            self.scoring_lines(event).await?
        };
        let lines = match self
            .current_lines(&event.source, window, &event.locations, &event.metrics)
            .await?
        {
            Ok(fresh) => fresh,
            Err(_) => {
                // Fall back per missing pair to the previous round's / event's frozen lines
                // so a live multi-month season never stalls on a refit gap.
                fallback_lines
            }
        };
        if !lines.is_empty() {
            self.db
                .store_round_lines(event.id, round.round_number, lines.clone())
                .await?;
        }
        Ok(lines)
    }

    /// Refreshes readings, scores entries, and attests events whose signing
    /// date has passed. Safe to repeat: attestation happens at most once per
    /// event. A failing event is logged and does not stop the others. An
    /// event is read only when its status calls for it: not before its
    /// observation window, and not while it waits out a failure.
    pub async fn etl_data(&self, etl_process_id: u64) -> Result<EtlSummary, Error> {
        self.etl_data_until(etl_process_id, &CancellationToken::new())
            .await
    }

    /// As [`Self::etl_data`], but stops between events once `stop` is cancelled. A process
    /// shutting down then releases its processing lease without waiting out a long pass, which
    /// its stop timeout could cut short, leaving the next process locked out until the lease
    /// expires. The events left over are read on the next pass.
    pub async fn etl_data_until(
        &self,
        etl_process_id: u64,
        stop: &CancellationToken,
    ) -> Result<EtlSummary, Error> {
        let events = self.db.events_to_settle(self.now()).await?;
        info!("etl {etl_process_id}: {} events to settle", events.len());
        let ids: Vec<Uuid> = events.iter().map(|event| event.id).collect();
        let blocks = self.db.settlement_blocks(&ids).await?;
        self.forget_all_but(&ids);
        let mut summary = EtlSummary::default();
        let total = events.len();
        for (done, event) in events.into_iter().enumerate() {
            if stop.is_cancelled() {
                info!(
                    "etl {etl_process_id}: stopping; {} events left for the next pass",
                    total - done
                );
                break;
            }
            let id = event.id;
            let result = match self.step_for(&event, blocks.get(&id)) {
                Step::SkipLive => {
                    summary.skipped_live += 1;
                    continue;
                }
                Step::SkipBackedOff => {
                    summary.skipped_backed_off += 1;
                    continue;
                }
                Step::SkipFresh => {
                    summary.skipped_fresh += 1;
                    continue;
                }
                Step::SkipUnsettleable => {
                    summary.skipped_unsettleable += 1;
                    continue;
                }
                Step::AwaitCollection => {
                    summary.awaiting_collection += 1;
                    self.note_awaiting_collection(&event, blocks.get(&id)).await;
                    continue;
                }
                Step::SettleWithoutEntries => {
                    let settled = self.settle_without_entries(&event).await;
                    if matches!(settled, Ok(true)) {
                        summary.settled_without_entries += 1;
                    }
                    settled.map(|_| SettlementOutcome::Unchanged)
                }
                Step::Read => {
                    summary.refreshed += 1;
                    self.process_event(event).await
                }
            };
            match result {
                Ok(SettlementOutcome::Attested) => summary.attested += 1,
                Ok(SettlementOutcome::Expired) => summary.expired += 1,
                Ok(SettlementOutcome::Unchanged) => {}
                Err(error) => {
                    summary.failed += 1;
                    error!("etl {etl_process_id}: event {id} failed: {error:#}");
                }
            }
            // Each read allocates hundreds of megabytes that glibc would
            // otherwise keep: hand them back before the next event.
            crate::heavy::release_freed_memory();
        }
        info!(
            "etl {etl_process_id}: done, {} attested, {} failed, {} refreshed, \
             {} skipped as live, {} skipped as backed off, {} skipped as recently refreshed, \
             {} settled without entries, {} expired before finalization, \
             {} awaiting a collection, {} unsettleable",
            summary.attested,
            summary.failed,
            summary.refreshed,
            summary.skipped_live,
            summary.skipped_backed_off,
            summary.skipped_fresh,
            summary.settled_without_entries,
            summary.expired,
            summary.awaiting_collection,
            summary.skipped_unsettleable
        );
        Ok(summary)
    }

    /// Tells the oracle when the newest published observation collection
    /// started, so settlement checks can wait for the collection they need
    /// (see [`settlement_step`]). Called before each pass by a process that
    /// knows; without it checks run on timers alone.
    pub fn set_latest_collection(&self, started: Option<OffsetDateTime>) {
        self.etl_memory().collection = started;
    }

    /// Records why an event past its signing date was left unread, unless a
    /// settlement check already recorded its own reason.
    async fn note_awaiting_collection(&self, event: &EventRecord, block: Option<&SettlementBlock>) {
        if block.is_some_and(|block| block.checked_at >= event.signing_date) {
            return;
        }
        let block = SettlementBlock {
            code: AWAITING_COLLECTION.into(),
            message: "the observation collection that checks the end of the window has not \
                      been published yet"
                .into(),
            checked_at: self.now(),
        };
        if let Err(error) = self.db.set_settlement_block(event.id, block, true).await {
            warn!(
                "event {}: cannot record that it awaits a collection: {error:#}",
                event.id
            );
        }
    }

    /// When `block`, the stored block of the unsigned event `id`, lets the
    /// event be read again.
    pub fn next_attempt(
        &self,
        id: Uuid,
        signing_date: OffsetDateTime,
        block: &SettlementBlock,
    ) -> NextAttempt {
        if block.is_final() {
            return NextAttempt::Never;
        }
        if block.code == AWAITING_COLLECTION {
            return NextAttempt::NextCollection;
        }
        let now = self.now();
        let memory = self.etl_memory();
        match memory.failures.get(&id) {
            Some(failure)
                if failure.coverage
                    && memory.collection.is_some()
                    && now < signing_date.saturating_add(COLLECTION_SETTLING) =>
            {
                NextAttempt::NextCollection
            }
            Some(failure) => NextAttempt::At(failure.at + retry_delay(failure.count)),
            None => NextAttempt::At(block.checked_at + retry_delay(1)),
        }
    }

    /// Events with entries whose signing date has passed without an
    /// attestation, oldest signing date first, with why and when each is
    /// read next. Events past their expiry are left out.
    pub async fn overdue_events(&self) -> Result<Vec<OverdueEvent>, Error> {
        let now = self.now();
        let mut events: Vec<EventRecord> = self
            .db
            .events_to_settle(now)
            .await?
            .into_iter()
            .filter(|event| signing_due(event, now) && event.total_entries > 0)
            .collect();
        events.sort_by_key(|event| event.signing_date);
        let ids: Vec<Uuid> = events.iter().map(|event| event.id).collect();
        let mut blocks = self.db.settlement_blocks(&ids).await?;
        Ok(events
            .into_iter()
            .map(|event| {
                let block = blocks.remove(&event.id);
                OverdueEvent {
                    next_attempt: block
                        .as_ref()
                        .map(|block| self.next_attempt(event.id, event.signing_date, block)),
                    id: event.id,
                    locations: event.locations,
                    signing_date: event.signing_date,
                    expires_at: event.signing_date.saturating_add(EXPIRY_AFTER_SIGNING),
                    total_entries: event.total_entries,
                    block,
                }
            })
            .collect())
    }

    fn etl_memory(&self) -> MutexGuard<'_, EtlMemory> {
        self.etl.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Drops what is remembered about events that left processing: signed,
    /// expired, or settled without entries.
    fn forget_all_but(&self, ids: &[Uuid]) {
        let ids: HashSet<&Uuid> = ids.iter().collect();
        let mut memory = self.etl_memory();
        memory.refreshed.retain(|id, _| ids.contains(id));
        memory.failures.retain(|id, _| ids.contains(id));
    }

    /// The step for `event` now. A new process remembers no failures, so a
    /// stored `block` counts as the event's first, unless it only records
    /// that the event waited for a collection.
    fn step_for(&self, event: &EventRecord, block: Option<&SettlementBlock>) -> Step {
        let now = self.now();
        let memory = self.etl_memory();
        let failure = memory.failures.get(&event.id).copied().or_else(|| {
            block
                .filter(|block| block.code != AWAITING_COLLECTION)
                .map(|block| Failure {
                    count: 1,
                    at: block.checked_at,
                    coverage: false,
                    collection: None,
                })
        });
        settlement_step(
            event,
            now,
            memory.refreshed.get(&event.id).copied(),
            failure,
            block.is_some_and(SettlementBlock::is_final),
            memory.collection,
        )
    }

    /// Counts a failed read at `now` and returns it. Failures from before
    /// the signing date do not lengthen the wait between settlement checks.
    /// `coverage` says the published observations did not cover the window.
    fn remember_failure(
        &self,
        event: &EventRecord,
        now: OffsetDateTime,
        coverage: bool,
    ) -> Failure {
        let mut memory = self.etl_memory();
        let earlier = memory
            .failures
            .get(&event.id)
            .filter(|failure| failure.next_attempt(event, now).is_some())
            .map_or(0, |failure| failure.count);
        let failure = Failure {
            count: earlier.saturating_add(1),
            at: now,
            coverage,
            collection: memory.collection,
        };
        memory.failures.insert(event.id, failure);
        failure
    }

    fn remember_refresh(&self, event: Uuid, now: OffsetDateTime) {
        let mut memory = self.etl_memory();
        memory.failures.remove(&event);
        memory.refreshed.insert(event, now);
    }

    /// Reports attestation, expiry, or a provisional refresh.
    async fn process_event(&self, event: EventRecord) -> Result<SettlementOutcome, Error> {
        let result = self.refresh_event(&event).await;
        let now = self.now();
        match &result {
            Ok(_) => self.remember_refresh(event.id, now),
            Err(error) => {
                let source_coverage = matches!(error, Error::Source(SourceError::Coverage(_)));
                let failure = self.remember_failure(&event, now, source_coverage);
                let code = match error {
                    Error::Source(SourceError::DataQuality { .. }) => "data_quality",
                    Error::Source(SourceError::SettlementBlocked(_)) => "incomplete_readings",
                    Error::Source(SourceError::BaselineUnavailable(_)) => BASELINE_UNAVAILABLE,
                    Error::Source(_) => "source_unavailable",
                    _ => "processing_failed",
                };
                if code == BASELINE_UNAVAILABLE {
                    warn!(
                        "event {} cannot be attested and will not be read again: {error}",
                        event.id
                    );
                } else {
                    warn!(
                        "event {}: failure {} in a row; next attempt at {}",
                        event.id,
                        failure.count,
                        now + retry_delay(failure.count)
                    );
                }
                self.db
                    .set_settlement_block(
                        event.id,
                        SettlementBlock {
                            code: code.into(),
                            message: error.to_string(),
                            checked_at: now,
                        },
                        source_coverage,
                    )
                    .await?;
            }
        }
        result
    }

    /// Closes an event that reached its signing date without entries. It
    /// has no outcome to sign, so nothing about its source can hold this
    /// back: the last readings are stored for display when they can be read.
    /// Returns whether this call closed the event.
    async fn settle_without_entries(&self, event: &EventRecord) -> Result<bool, Error> {
        let window = ObservationWindow {
            start: event.start_observation_date,
            end: event.end_observation_date,
        };
        match self.source_for(event) {
            Ok(source) => match source.readings(window, &event.locations).await {
                Ok(readings) => self.db.replace_readings(event.id, readings).await?,
                Err(error) => info!("event {} keeps its stored readings: {error:#}", event.id),
            },
            Err(error) => info!("event {} keeps its stored readings: {error:#}", event.id),
        }
        let settled = self.db.settle_without_entries(event.id, self.now()).await?;
        if settled {
            warn!(
                "event {} reached its signing date without entries; settled without an outcome",
                event.id
            );
        }
        Ok(settled)
    }

    async fn refresh_event(&self, event: &EventRecord) -> Result<SettlementOutcome, Error> {
        if self.now() >= event.signing_date.saturating_add(EXPIRY_AFTER_SIGNING) {
            return Ok(SettlementOutcome::Expired);
        }
        if event.scoring_rules.is_streak() {
            return self.refresh_streak_event(event).await;
        }
        let source = self.source_for(event)?;
        let window = ObservationWindow {
            start: event.start_observation_date,
            end: event.end_observation_date,
        };
        let now = self.now();
        let signing_due = signing_due(event, now);
        let lines = self.scoring_lines(event).await?;
        let readings = if signing_due {
            // A line its reports already decide settles through an outage
            // settlement does not otherwise tolerate.
            let cuts: Vec<LineCuts> = match event.scoring_rules {
                ScoringRules::Lines => lines
                    .iter()
                    .map(|line| {
                        let band = line.band();
                        LineCuts {
                            target: line.target.clone(),
                            metric: line.metric.clone(),
                            lower: band.lower,
                            upper: band.upper,
                        }
                    })
                    .collect(),
                ScoringRules::Showdown | ScoringRules::ShowdownAdjusted => lines
                    .iter()
                    .map(|line| {
                        let (lower, upper) = scoring::showdown_settled_cuts(line.band());
                        LineCuts {
                            target: line.target.clone(),
                            metric: line.metric.clone(),
                            lower,
                            upper,
                        }
                    })
                    .collect(),
                ScoringRules::Fixed | ScoringRules::Streak => Vec::new(),
            };
            if event.scoring_rules == ScoringRules::ShowdownAdjusted {
                adjusted_readings(source.as_ref(), event, window, &cuts).await?
            } else {
                let readings = source
                    .settlement_readings_with_lines(
                        window,
                        &event.locations,
                        event.signing_date,
                        &event.metrics,
                        &cuts,
                    )
                    .await?;
                validate_settlement_readings(event, &readings)?;
                readings
            }
        } else {
            source.readings(window, &event.locations).await?
        };
        // Neither stale saved readings nor progress scores can pass the strict
        // gate. Validation finishes before replacing either stored value.
        let entries = self.db.event_entries(event.id).await?;
        if signing_due {
            validate_lines(event, source.as_ref(), &lines)?;
        }
        let rule = |target: &str, metric: &str| match event.scoring_rules {
            ScoringRules::Fixed => source
                .metric(metric)
                .map(|metric| PickRule::Fixed(metric.par)),
            ScoringRules::Lines => {
                if source
                    .metric(metric)
                    .is_some_and(|m| m.par == ParRule::Categorical)
                {
                    Some(PickRule::CategoricalLine)
                } else {
                    lines
                        .iter()
                        .find(|line| line.target == target && line.metric == metric)
                        .map(|line| PickRule::Line(line.band()))
                }
            }
            ScoringRules::Showdown | ScoringRules::ShowdownAdjusted => {
                if source
                    .metric(metric)
                    .is_some_and(|m| m.par == ParRule::Categorical)
                {
                    Some(PickRule::CategoricalShowdown)
                } else {
                    lines
                        .iter()
                        .find(|line| line.target == target && line.metric == metric)
                        .map(|line| PickRule::Showdown(line.band()))
                }
            }
            ScoringRules::Streak => None,
        };
        let scored = entries
            .iter()
            .map(|entry| {
                let base_score = scoring::base_score(&entry.picks, &readings, &event.metrics, rule);
                let base_score = if event.scoring_rules == ScoringRules::ShowdownAdjusted {
                    let available = |p: &&scoring::Pick| {
                        readings.iter().any(|r| {
                            r.target == p.target
                                && r.metric == p.metric
                                && r.observed.is_some_and(f64::is_finite)
                                && r.baseline.is_some_and(f64::is_finite)
                        })
                    };
                    let surviving = entry.picks.iter().filter(available).count();
                    let captain = entry.picks.iter().filter(available).any(|p| p.captain);
                    let rank = scoring::adjusted_showdown_rank(base_score, surviving, captain);
                    if signing_due && rank.is_none() {
                        return Err(Error::Source(SourceError::SettlementBlocked(
                            "fewer than three verified picks or invalid score".into(),
                        )));
                    }
                    rank.unwrap_or(0)
                } else {
                    base_score
                };
                Ok(Scored {
                    id: entry.id,
                    base_score,
                    total_score: scoring::total_score(entry.id, base_score)?,
                })
            })
            .collect::<Result<Vec<Scored>, Error>>()?;
        if signing_due && !scored.is_empty() {
            return self.attest(event, &scored, readings).await;
        }
        self.db.replace_readings(event.id, readings).await?;
        self.db.update_entry_scores(entry_scores(&scored)).await?;
        Ok(SettlementOutcome::Unchanged)
    }

    /// Multi-round settlement loop for `streak` events: freezes lines for newly
    /// opened rounds, refreshes provisional readings during active observation
    /// windows, settles finished rounds (with station-outage push grace), and
    /// attests early as soon as the season outcome is mathematically decided.
    async fn refresh_streak_event(&self, event: &EventRecord) -> Result<SettlementOutcome, Error> {
        let Some(config) = event.streak else {
            return Err(SourceError::SettlementBlocked(format!(
                "streak event {} is missing streak configuration",
                event.id
            ))
            .into());
        };
        let entries = self.db.event_entries(event.id).await?;
        if entries.is_empty() {
            return Ok(SettlementOutcome::Unchanged);
        }
        let source = self.source_for(event)?;
        let rounds = self.db.event_rounds(event.id).await?;
        let mut lines_by_round = self.db.round_lines(event.id).await?;
        let picks_by_round = self.db.round_picks(event.id).await?;
        let mut standings = self.db.streak_standings(event.id).await?;
        if standings.is_empty() {
            standings = entries
                .iter()
                .map(|entry| StreakStanding::initial(entry.id))
                .collect();
        }
        let now = self.now();
        for round in &rounds {
            if round.settled_at.is_some() {
                continue;
            }
            if now < round.open_at {
                break;
            }
            let round_lines = match lines_by_round.get(&round.round_number) {
                Some(existing) if !existing.is_empty() => existing.clone(),
                _ => {
                    let frozen = self
                        .freeze_round_lines(event, round, &lines_by_round)
                        .await?;
                    lines_by_round.insert(round.round_number, frozen.clone());
                    frozen
                }
            };
            if now < round.start_observation_date {
                break;
            }
            let round_window = ObservationWindow {
                start: round.start_observation_date,
                end: round.end_observation_date,
            };
            let settle_delay = if event.metrics.iter().any(|m| m == noaa::SNOW_AMT) {
                STREAK_SNOW_SETTLE_DELAY
            } else {
                STREAK_ROUND_SETTLE_DELAY
            };
            let round_signing_date =
                (round.end_observation_date + settle_delay).min(event.signing_date);
            if now < round_signing_date {
                if let Ok(provisional) = source.readings(round_window, &event.locations).await {
                    let _ = self.db.replace_readings(event.id, provisional).await;
                }
                break;
            }
            // Round settlement delay has passed: settle this round.
            let round_picks = picks_by_round
                .get(&round.round_number)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let alive_ids: HashSet<Uuid> = standings
                .iter()
                .filter(|s| s.alive)
                .map(|s| s.entry_id)
                .collect();
            let active_picks: Vec<&StreakRoundPick> = round_picks
                .iter()
                .filter(|p| alive_ids.contains(&p.entry_id))
                .collect();
            let picked_targets: Vec<String> = {
                let mut set = HashSet::new();
                active_picks
                    .iter()
                    .filter(|p| set.insert(p.target.clone()))
                    .map(|p| p.target.clone())
                    .collect()
            };
            let picked_metrics: Vec<String> = {
                let mut set = HashSet::new();
                active_picks
                    .iter()
                    .filter(|p| set.insert(p.metric.clone()))
                    .map(|p| p.metric.clone())
                    .collect()
            };
            let outage_deadline =
                (round.end_observation_date + STREAK_ROUND_OUTAGE_GRACE).min(event.signing_date);
            let round_readings = if picked_targets.is_empty() {
                Vec::new()
            } else {
                let cuts: Vec<LineCuts> = round_lines
                    .iter()
                    .filter(|l| {
                        picked_targets.contains(&l.target) && picked_metrics.contains(&l.metric)
                    })
                    .map(|line| {
                        let (lower, upper) = scoring::streak_settled_cuts(line.band());
                        LineCuts {
                            target: line.target.clone(),
                            metric: line.metric.clone(),
                            lower,
                            upper,
                        }
                    })
                    .collect();
                match source
                    .settlement_readings_with_lines(
                        round_window,
                        &picked_targets,
                        round_signing_date,
                        &picked_metrics,
                        &cuts,
                    )
                    .await
                {
                    Ok(readings) => {
                        let missing = active_picks.iter().any(|pick| {
                            !readings.iter().any(|r| {
                                r.target == pick.target
                                    && r.metric == pick.metric
                                    && r.baseline.is_some_and(f64::is_finite)
                                    && r.observed.is_some_and(f64::is_finite)
                            })
                        });
                        if missing && now < outage_deadline {
                            return Err(SourceError::SettlementBlocked(format!(
                                "streak event {} round {} awaiting verified readings",
                                event.id, round.round_number
                            ))
                            .into());
                        }
                        readings
                    }
                    Err(error) if now < outage_deadline => return Err(error.into()),
                    Err(error) => {
                        warn!(
                            "streak event {} round {} passed outage grace ({}); resolving missing picks as push",
                            event.id, round.round_number, error
                        );
                        source
                            .readings(round_window, &picked_targets)
                            .await
                            .unwrap_or_default()
                    }
                }
            };
            let mut pick_results: Vec<(Uuid, StreakPickOutcome, u64)> = Vec::new();
            for standing in &mut standings {
                if !standing.alive {
                    continue;
                }
                let maybe_pick = active_picks
                    .iter()
                    .find(|p| p.entry_id == standing.entry_id);
                match maybe_pick {
                    None => {
                        scoring::apply_streak_round(
                            standing,
                            round.round_number,
                            config.strikes_allowed,
                            None,
                        );
                    }
                    Some(pick) => {
                        let band = round_lines
                            .iter()
                            .find(|l| l.target == pick.target && l.metric == pick.metric)
                            .map(Line::band);
                        let reading = round_readings
                            .iter()
                            .find(|r| r.target == pick.target && r.metric == pick.metric);
                        let (outcome, margin) = match (band, reading) {
                            (Some(band), Some(reading)) => match scoring::streak_pick_result(
                                pick.prediction,
                                config.pick_mode,
                                band,
                                reading,
                            ) {
                                Some((true, margin)) => (StreakPickOutcome::Win, margin),
                                Some((false, _)) => (StreakPickOutcome::Loss, 0),
                                None => (StreakPickOutcome::Push, 0),
                            },
                            _ => (StreakPickOutcome::Push, 0),
                        };
                        pick_results.push((standing.entry_id, outcome, margin));
                        scoring::apply_streak_round(
                            standing,
                            round.round_number,
                            config.strikes_allowed,
                            Some((outcome, margin)),
                        );
                    }
                }
            }
            let scored = standings
                .iter()
                .map(|standing| {
                    let base = scoring::streak_base_score(
                        standing,
                        config.strikes_allowed,
                        round.round_number,
                    );
                    Ok(Scored {
                        id: standing.entry_id,
                        base_score: base,
                        total_score: scoring::total_score(standing.entry_id, base)?,
                    })
                })
                .collect::<Result<Vec<Scored>, NotUuidV7>>()?;
            let committed = self
                .db
                .settle_streak_round(
                    event.id,
                    round.round_number,
                    now,
                    round_readings.clone(),
                    pick_results,
                    standings.clone(),
                    entry_scores(&scored),
                )
                .await?;
            if committed {
                info!(
                    "streak event {} settled round {}/{} ({} alive)",
                    event.id,
                    round.round_number,
                    config.total_rounds,
                    standings.iter().filter(|s| s.alive).count()
                );
            }
            if scoring::streak_season_complete(
                &standings,
                round.round_number,
                config.total_rounds,
                config.strikes_allowed,
            ) {
                return self.attest(event, &scored, round_readings).await;
            }
        }
        // If all rounds were already settled before a crash/restart before attestation, attest now.
        if rounds.iter().all(|r| r.settled_at.is_some())
            || scoring::streak_season_complete(
                &standings,
                rounds
                    .iter()
                    .filter(|r| r.settled_at.is_some())
                    .map(|r| r.round_number)
                    .max()
                    .unwrap_or(0),
                config.total_rounds,
                config.strikes_allowed,
            )
        {
            let settled_rounds = rounds
                .iter()
                .filter(|r| r.settled_at.is_some())
                .map(|r| r.round_number)
                .max()
                .unwrap_or(0);
            if settled_rounds > 0 {
                let scored = standings
                    .iter()
                    .map(|standing| {
                        let base = scoring::streak_base_score(
                            standing,
                            config.strikes_allowed,
                            settled_rounds,
                        );
                        Ok(Scored {
                            id: standing.entry_id,
                            base_score: base,
                            total_score: scoring::total_score(standing.entry_id, base)?,
                        })
                    })
                    .collect::<Result<Vec<Scored>, NotUuidV7>>()?;
                return self.attest(event, &scored, Vec::new()).await;
            }
        }
        Ok(SettlementOutcome::Unchanged)
    }

    /// The lines a `lines` or `showdown` event scores against; empty for `fixed` events.
    async fn scoring_lines(&self, event: &EventRecord) -> Result<Vec<Line>, Error> {
        Ok(if event.scoring_rules.uses_lines() {
            self.db
                .event_lines(&[event.id])
                .await?
                .remove(&event.id)
                .unwrap_or_default()
        } else {
            vec![]
        })
    }

    /// Signs the outcome for `scored`. The attestation is computed from the
    /// same readings and scores committed with it, and only for an announced outcome.
    /// Returns the finalization outcome after the writer rechecks expiry.
    async fn attest(
        &self,
        event: &EventRecord,
        scored: &[Scored],
        readings: Vec<Reading>,
    ) -> Result<SettlementOutcome, Error> {
        let winners = scoring::winning_indices(scored, event.number_of_places_win);
        let message = scoring::outcome_message(&winners);
        let announcement = self
            .db
            .event_announcement(event.id)
            .await?
            .ok_or(Error::EventNotFound(event.id))?;
        if self.now() >= event.signing_date.saturating_add(EXPIRY_AFTER_SIGNING) {
            return Ok(SettlementOutcome::Expired);
        }
        let attestation = self
            .key
            .attest(
                event.id,
                &event.nonce,
                &announcement.locking_points,
                &message,
            )
            .map_err(|source| Error::Attest {
                event: event.id,
                source,
            })?;
        let stored = self
            .db
            .settle_event(
                event.id,
                readings,
                entry_scores(scored),
                attestation,
                self.clock.clone(),
            )
            .await?;
        match stored {
            SettlementOutcome::Attested => {
                info!("attested event {} with winners {winners:?}", event.id);
                self.queue_publication(event.id, Stage::Attested).await;
            }
            SettlementOutcome::Unchanged => {
                info!("event {} already finalized; kept its attestation", event.id);
            }
            SettlementOutcome::Expired => {
                info!("event {} reached expiry before finalization", event.id);
            }
        }
        Ok(stored)
    }
}

fn entry_scores(scored: &[Scored]) -> Vec<EntryScore> {
    scored
        .iter()
        .map(|scored| EntryScore {
            id: scored.id,
            total_score: scored.total_score,
            base_score: i64::try_from(scored.base_score).unwrap_or(i64::MAX),
        })
        .collect()
}

/// A `lines` or `showdown` event needs its line for every calibrated (non-categorical)
/// enabled pair; they are stored with the event, so a missing one means the record is damaged.
fn validate_lines(
    event: &EventRecord,
    source: &dyn OutcomeSource,
    lines: &[Line],
) -> Result<(), SourceError> {
    if !event.scoring_rules.uses_lines() {
        return Ok(());
    }
    let missing: Vec<String> = event
        .locations
        .iter()
        .flat_map(|target| event.metrics.iter().map(move |metric| (target, metric)))
        .filter(|(_, metric)| {
            source
                .metric(metric)
                .is_none_or(|m| m.par != ParRule::Categorical)
        })
        .filter(|(target, metric)| {
            lines
                .iter()
                .filter(|line| &&line.target == target && &&line.metric == metric)
                .count()
                != 1
        })
        .map(|(target, metric)| format!("{target}/{metric}"))
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(SourceError::SettlementBlocked(format!(
            "the event's line is missing for: {}",
            missing.join(", ")
        )))
    }
}

#[derive(Debug)]
struct AdjustedCoverageBlock(String);

impl std::fmt::Display for AdjustedCoverageBlock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AdjustedCoverageBlock {}

enum AdjustedPairFailure {
    Coverage(String),
    DataQuality {
        rejected_reports: u64,
        unverified_reports: u64,
    },
    BaselineUnavailable(String),
    Missing(&'static str),
}

impl AdjustedPairFailure {
    fn reason(&self) -> String {
        match self {
            Self::Coverage(reason) => reason.clone(),
            Self::DataQuality {
                rejected_reports,
                unverified_reports,
            } => format!(
                "observation quality ({rejected_reports} rejected, {unverified_reports} unverified)"
            ),
            Self::BaselineUnavailable(detail) => format!("baseline unavailable ({detail})"),
            Self::Missing(reason) => (*reason).into(),
        }
    }
}

struct IncompleteStation<'a> {
    target: &'a str,
    failures: Vec<(&'a str, AdjustedPairFailure)>,
}

impl IncompleteStation<'_> {
    fn has_baseline_unavailable(&self) -> bool {
        self.failures
            .iter()
            .any(|(_, failure)| matches!(failure, AdjustedPairFailure::BaselineUnavailable(_)))
    }

    fn is_coverage_only(&self) -> bool {
        !self.failures.is_empty()
            && self
                .failures
                .iter()
                .all(|(_, failure)| matches!(failure, AdjustedPairFailure::Coverage(_)))
    }

    fn summary(&self) -> String {
        let mut grouped: Vec<(Vec<&str>, String)> = Vec::new();
        for (metric, failure) in &self.failures {
            let reason = failure.reason();
            if let Some((metrics, _)) = grouped.iter_mut().find(|(_, existing)| existing == &reason)
            {
                metrics.push(metric);
            } else {
                grouped.push((vec![*metric], reason));
            }
        }
        let parts: Vec<String> = grouped
            .into_iter()
            .map(|(metrics, reason)| format!("{}: {reason}", metrics.join(", ")))
            .collect();
        format!("{} ({})", self.target, parts.join("; "))
    }
}

fn classify_adjusted_block(incomplete: &[IncompleteStation<'_>]) -> SourceError {
    let details = incomplete
        .iter()
        .map(IncompleteStation::summary)
        .collect::<Vec<_>>()
        .join("; ");
    let baseline_unavailable_stations = incomplete
        .iter()
        .filter(|station| station.has_baseline_unavailable())
        .count();
    if baseline_unavailable_stations > 1 {
        return SourceError::BaselineUnavailable(format!(
            "at least two adjusted Showdown stations ({details})"
        ));
    }
    let message =
        format!("adjusted Showdown requires four complete stations; incomplete: {details}");
    if incomplete
        .iter()
        .all(|station| station.has_baseline_unavailable() || station.is_coverage_only())
    {
        return SourceError::Coverage(Box::new(AdjustedCoverageBlock(message)));
    }
    SourceError::SettlementBlocked(message)
}

/// Every enabled pair must occur exactly once with finite values. An absent
/// station, forecast, metric, or duplicate cannot become an all-zero refund.
async fn adjusted_readings(
    source: &dyn OutcomeSource,
    event: &EventRecord,
    window: ObservationWindow,
    cuts: &[LineCuts],
) -> Result<Vec<Reading>, SourceError> {
    match source
        .settlement_readings_with_lines(
            window,
            &event.locations,
            event.signing_date,
            &event.metrics,
            cuts,
        )
        .await
    {
        Ok(rows) if validate_settlement_readings(event, &rows).is_ok() => return Ok(rows),
        Ok(_)
        | Err(
            SourceError::Coverage(_)
            | SourceError::DataQuality { .. }
            | SourceError::BaselineUnavailable(_),
        ) => {}
        Err(other) => return Err(other),
    }
    let mut verified = Vec::new();
    let mut incomplete = Vec::new();
    for target in &event.locations {
        let mut failures = Vec::new();
        for metric in &event.metrics {
            let result = source
                .settlement_readings_with_lines(
                    window,
                    std::slice::from_ref(target),
                    event.signing_date,
                    std::slice::from_ref(metric),
                    cuts,
                )
                .await;
            match result {
                Ok(rows) => {
                    let mut pair = rows
                        .into_iter()
                        .filter(|r| &r.target == target && &r.metric == metric);
                    match (pair.next(), pair.next()) {
                        (Some(r), None) => match (
                            r.baseline.is_some_and(f64::is_finite),
                            r.observed.is_some_and(f64::is_finite),
                        ) {
                            (true, true) => verified.push(r),
                            (false, false) => failures.push((
                                metric.as_str(),
                                AdjustedPairFailure::Missing("missing baseline and observation"),
                            )),
                            (false, true) => failures.push((
                                metric.as_str(),
                                AdjustedPairFailure::Missing("missing baseline"),
                            )),
                            (true, false) => failures.push((
                                metric.as_str(),
                                AdjustedPairFailure::Missing("missing observation"),
                            )),
                        },
                        (_, Some(_)) => {
                            return Err(SourceError::SettlementBlocked(format!(
                                "duplicate reading for {target}/{metric}"
                            )));
                        }
                        (None, None) => {
                            failures.push((
                                metric.as_str(),
                                AdjustedPairFailure::Missing("missing reading"),
                            ));
                        }
                    }
                }
                Err(SourceError::Coverage(err)) => {
                    failures.push((
                        metric.as_str(),
                        AdjustedPairFailure::Coverage(err.to_string()),
                    ));
                }
                Err(SourceError::DataQuality {
                    rejected_reports,
                    unverified_reports,
                }) => {
                    failures.push((
                        metric.as_str(),
                        AdjustedPairFailure::DataQuality {
                            rejected_reports,
                            unverified_reports,
                        },
                    ));
                }
                Err(SourceError::BaselineUnavailable(detail)) => {
                    failures.push((
                        metric.as_str(),
                        AdjustedPairFailure::BaselineUnavailable(detail),
                    ));
                }
                Err(other) => return Err(other),
            }
        }
        if !failures.is_empty() {
            incomplete.push(IncompleteStation {
                target: target.as_str(),
                failures,
            });
        }
    }
    if incomplete.len() > 1 {
        return Err(classify_adjusted_block(&incomplete));
    }
    Ok(verified)
}

fn validate_settlement_readings(
    event: &EventRecord,
    readings: &[Reading],
) -> Result<(), SourceError> {
    let mut missing = Vec::new();
    for target in &event.locations {
        for metric in &event.metrics {
            let matches = readings
                .iter()
                .filter(|reading| &reading.target == target && &reading.metric == metric)
                .collect::<Vec<_>>();
            if matches.len() != 1
                || !matches[0].baseline.is_some_and(f64::is_finite)
                || !matches[0].observed.is_some_and(f64::is_finite)
            {
                missing.push(format!("{target}/{metric}"));
            }
        }
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(SourceError::SettlementBlocked(format!(
            "verified baseline and observation required for every enabled pair; missing or ambiguous: {}",
            missing.join(", ")
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    const START: OffsetDateTime = datetime!(2030-01-01 00:00 UTC);

    /// An unsigned event observing a day from [`START`], signed two hours
    /// after its window.
    fn event(entries: usize) -> EventRecord {
        let directory = tempfile::tempdir().unwrap();
        let key = SigningKey::load_or_create(&directory.path().join("oracle.pem")).unwrap();
        let id = Uuid::now_v7();
        EventRecord {
            id,
            source: "noaa_weather".into(),
            signing_date: START + Duration::hours(26),
            start_observation_date: START,
            end_observation_date: START + Duration::hours(24),
            locations: vec!["KORD".into()],
            metrics: vec!["temp_high".into()],
            number_of_values_per_entry: 1,
            total_allowed_entries: 3,
            number_of_places_win: 1,
            nonce: key.new_event_nonce(id),
            coordinator_pubkey: "npub1coordinator".into(),
            attestation: None,
            total_entries: entries,
            unlisted: false,
            scoring_rules: ScoringRules::Fixed,
            settled_without_entries_at: None,
            streak: None,
        }
    }

    fn failure(count: u32, at: OffsetDateTime) -> Option<Failure> {
        Some(Failure {
            count,
            at,
            coverage: false,
            collection: None,
        })
    }

    /// A failed check that found the observations short of the window while
    /// the newest collection had started at `collection`.
    fn coverage_failure(at: OffsetDateTime, collection: OffsetDateTime) -> Option<Failure> {
        Some(Failure {
            count: 1,
            at,
            coverage: true,
            collection: Some(collection),
        })
    }

    #[test]
    fn the_wait_after_a_failure_doubles_up_to_six_hours() {
        let minutes: Vec<i64> = (1..=8)
            .map(|failures| retry_delay(failures).whole_minutes())
            .collect();
        assert_eq!(minutes, vec![15, 30, 60, 120, 240, 360, 360, 360]);
        assert_eq!(retry_delay(0), FIRST_RETRY);
        assert_eq!(retry_delay(u32::MAX), LONGEST_RETRY);
    }

    #[test]
    fn a_live_event_is_skipped_whatever_is_remembered_about_it() {
        let event = event(3);
        let before = START - Duration::SECOND;
        assert_eq!(next_step(&event, before, None, None), Step::SkipLive);
        let failed = failure(1, before - Duration::hours(1));
        assert_eq!(next_step(&event, before, None, failed), Step::SkipLive);
        assert_eq!(next_step(&event, START, None, None), Step::Read);
    }

    #[test]
    fn a_running_event_is_read_again_once_its_readings_are_old() {
        let event = event(3);
        let refreshed = START + Duration::hours(1);
        let step = |after: Duration| next_step(&event, refreshed + after, Some(refreshed), None);
        assert_eq!(step(Duration::ZERO), Step::SkipFresh);
        assert_eq!(step(Duration::minutes(14)), Step::SkipFresh);
        assert_eq!(step(Duration::minutes(15)), Step::Read);
    }

    #[test]
    fn settlement_does_not_wait_for_provisional_readings_to_age() {
        let event = event(3);
        let completed = event.end_observation_date + Duration::minutes(1);
        assert_eq!(
            next_step(&event, completed, Some(event.end_observation_date), None),
            Step::SkipFresh
        );
        let refreshed = event.signing_date - Duration::minutes(1);
        assert_eq!(
            next_step(&event, event.signing_date, Some(refreshed), None),
            Step::Read
        );
    }

    #[test]
    fn a_failing_event_waits_out_its_failures() {
        let event = event(3);
        let failed_at = event.signing_date + Duration::minutes(1);
        let step = |count: u32, after: Duration| {
            next_step(&event, failed_at + after, None, failure(count, failed_at))
        };
        assert_eq!(step(1, Duration::minutes(14)), Step::SkipBackedOff);
        assert_eq!(step(1, Duration::minutes(15)), Step::Read);
        assert_eq!(step(2, Duration::minutes(29)), Step::SkipBackedOff);
        assert_eq!(step(2, Duration::minutes(30)), Step::Read);
        assert_eq!(step(9, Duration::minutes(359)), Step::SkipBackedOff);
        assert_eq!(step(9, Duration::hours(6)), Step::Read);
    }

    #[test]
    fn the_first_settlement_check_is_not_delayed_by_earlier_failures() {
        let event = event(3);
        let failed = failure(6, event.signing_date - Duration::minutes(5));
        let before = event.signing_date - Duration::minutes(1);
        assert_eq!(next_step(&event, before, None, failed), Step::SkipBackedOff);
        assert_eq!(
            next_step(&event, event.signing_date, None, failed),
            Step::Read
        );
    }

    #[test]
    fn the_first_settlement_check_waits_for_a_collection_that_can_cover_it() {
        let event = event(3);
        let signing = event.signing_date;
        let step = |now: OffsetDateTime, collection: Option<OffsetDateTime>| {
            settlement_step(&event, now, None, None, false, collection)
        };
        // The newest collection started well before the signing date: no
        // request in it was made after that date, so the check would fail.
        let earlier = signing - Duration::minutes(40);
        assert_eq!(
            step(signing + Duration::minutes(1), Some(earlier)),
            Step::AwaitCollection
        );
        // A run that started just before the signing date can hold one.
        assert_eq!(
            step(
                signing + Duration::minutes(8),
                Some(signing - COLLECTION_RUN)
            ),
            Step::Read
        );
        // The next collection is published: the first check runs then.
        let covering = signing + Duration::minutes(20);
        assert_eq!(
            step(covering + Duration::minutes(9), Some(covering)),
            Step::Read
        );
        // Without a known collection time, and once the settling time is
        // over, the timers decide as before.
        assert_eq!(step(signing + Duration::minutes(1), None), Step::Read);
        assert_eq!(
            step(signing + COLLECTION_SETTLING, Some(earlier)),
            Step::Read
        );
        // Before the signing date nothing changes.
        let before = signing - Duration::minutes(1);
        assert_eq!(step(before, Some(earlier)), Step::Read);
    }

    #[test]
    fn a_check_short_of_observations_runs_again_with_the_next_collection() {
        let event = event(3);
        let signing = event.signing_date;
        let seen = signing - Duration::minutes(3);
        let failed_at = signing + Duration::minutes(6);
        let step = |now: OffsetDateTime, collection: OffsetDateTime| {
            settlement_step(
                &event,
                now,
                None,
                coverage_failure(failed_at, seen),
                false,
                Some(collection),
            )
        };
        // The same collection cannot answer differently, timer or not.
        assert_eq!(
            step(failed_at + Duration::minutes(5), seen),
            Step::AwaitCollection
        );
        assert_eq!(
            step(failed_at + Duration::minutes(40), seen),
            Step::AwaitCollection
        );
        // A new one is read at once, before the fifteen-minute wait is over.
        let next = seen + Duration::hours(1);
        assert_eq!(step(next + Duration::minutes(9), next), Step::Read);
        // A gap that outlasts the settling time goes back to the timers.
        let late = signing + COLLECTION_SETTLING;
        assert_eq!(step(late, seen), Step::Read);
        let again = Some(Failure {
            count: 4,
            at: late,
            coverage: true,
            collection: Some(seen),
        });
        assert_eq!(
            settlement_step(
                &event,
                late + Duration::minutes(119),
                None,
                again,
                false,
                Some(seen)
            ),
            Step::SkipBackedOff
        );
        assert_eq!(
            settlement_step(
                &event,
                late + Duration::hours(2),
                None,
                again,
                false,
                Some(seen)
            ),
            Step::Read
        );
        // Other failures keep their timers while a collection is awaited.
        let other = failure(1, failed_at);
        assert_eq!(
            settlement_step(
                &event,
                failed_at + Duration::minutes(5),
                None,
                other,
                false,
                Some(next)
            ),
            Step::SkipBackedOff
        );
    }

    #[test]
    fn an_event_without_a_baseline_is_never_read_again() {
        let event = event(3);
        let signing = event.signing_date;
        let failed = failure(1, signing);
        for after in [Duration::ZERO, Duration::hours(7), Duration::hours(23)] {
            assert_eq!(
                settlement_step(&event, signing + after, None, failed, true, None),
                Step::SkipUnsettleable
            );
        }
        // Without entries there is no outcome to hold: it is closed as usual.
        let empty = self::event(0);
        assert_eq!(
            settlement_step(&empty, empty.signing_date, None, None, true, None),
            Step::SettleWithoutEntries
        );
    }

    #[test]
    fn creation_names_every_pair_without_a_baseline() {
        let planned = |target: &str, metric: &str, value: Option<f64>, reason: Option<&str>| {
            PlannedBaseline {
                target: target.into(),
                metric: metric.into(),
                value,
                reason: reason.map(str::to_owned),
            }
        };
        let targets = vec!["KORD".to_owned(), "PAGK".to_owned()];
        let metrics = vec!["temp_high".to_owned(), "wind_speed".to_owned()];
        let rows = vec![
            planned("KORD", "temp_high", Some(70.0), None),
            planned("KORD", "wind_speed", Some(9.0), None),
            planned("KORD", "rain_amt", None, Some("not scored")),
            planned("PAGK", "temp_high", Some(37.0), None),
            planned(
                "PAGK",
                "wind_speed",
                None,
                Some("native forecast value is missing"),
            ),
        ];
        assert_eq!(
            unplanned_baselines(&targets, &metrics, &rows),
            vec!["PAGK/wind_speed (native forecast value is missing)"]
        );
        // A pair the source did not assess, or assessed twice, has none.
        let mut twice = rows.clone();
        twice.push(planned("KORD", "temp_high", Some(71.0), None));
        twice.retain(|row| !(row.target == "PAGK" && row.metric == "temp_high"));
        assert_eq!(
            unplanned_baselines(&targets, &metrics, &twice),
            vec![
                "KORD/temp_high (the source has no forecast for it)",
                "PAGK/temp_high (the source has no forecast for it)",
                "PAGK/wind_speed (native forecast value is missing)",
            ]
        );
        let not_finite = vec![planned("KORD", "temp_high", Some(f64::NAN), None)];
        assert_eq!(
            unplanned_baselines(&targets[..1], &metrics[..1], &not_finite),
            vec!["KORD/temp_high (the source has no forecast for it)"]
        );
        // A source that plans nothing cannot tell: nothing is refused.
        assert!(unplanned_baselines(&targets, &metrics, &[]).is_empty());
    }

    #[test]
    fn an_event_without_entries_is_settled_at_its_signing_date() {
        let event = event(0);
        let before = event.signing_date - Duration::SECOND;
        assert_eq!(next_step(&event, before, None, None), Step::Read);
        // Nothing about its source can hold the event open.
        let failed = failure(3, event.signing_date);
        assert_eq!(
            next_step(&event, event.signing_date, None, failed),
            Step::SettleWithoutEntries
        );
    }

    struct StubSource {
        rejected: Vec<(String, String)>,
        coverage_gaps: Vec<(String, String, String)>,
        missing_baselines: Vec<(String, String)>,
        missing_observations: Vec<(String, String)>,
        nonfinite_baselines: Vec<(String, String)>,
        absent_readings: Vec<(String, String)>,
        duplicate_readings: Vec<(String, String)>,
        hard_errors: Vec<(String, String, &'static str)>,
        planned: Mutex<Vec<PlannedBaseline>>,
        fail_baseline_unavailable: std::sync::atomic::AtomicBool,
    }

    impl StubSource {
        fn new() -> Self {
            Self {
                planned: Mutex::new(Vec::new()),
                rejected: Vec::new(),
                coverage_gaps: Vec::new(),
                missing_baselines: Vec::new(),
                missing_observations: Vec::new(),
                nonfinite_baselines: Vec::new(),
                absent_readings: Vec::new(),
                duplicate_readings: Vec::new(),
                hard_errors: Vec::new(),
                fail_baseline_unavailable: std::sync::atomic::AtomicBool::new(false),
            }
        }
    }

    #[async_trait::async_trait]
    impl OutcomeSource for StubSource {
        fn id(&self) -> crate::sources::SourceId {
            crate::sources::SourceId::new("stub")
        }

        fn metrics(&self) -> &'static [crate::sources::Metric] {
            &[
                crate::sources::Metric {
                    id: "m1",
                    par: crate::sources::ParRule::Exact,
                    calibrated: true,
                },
                crate::sources::Metric {
                    id: "m2",
                    par: crate::sources::ParRule::Exact,
                    calibrated: true,
                },
            ]
        }

        fn validate_target(&self, _target: &str) -> Result<(), SourceError> {
            Ok(())
        }

        async fn line_targets(&self) -> Result<Vec<String>, SourceError> {
            Ok(vec!["KAAA".into(), "KBBB".into()])
        }

        async fn readings(
            &self,
            window: ObservationWindow,
            targets: &[String],
        ) -> Result<Vec<Reading>, SourceError> {
            if self
                .fail_baseline_unavailable
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(SourceError::BaselineUnavailable("KAAA/m1".into()));
            }
            let day = window.start.unix_timestamp() / 86_400;
            let mut out = Vec::new();
            for target in targets {
                for metric in ["m1", "m2"] {
                    out.push(Reading {
                        target: target.clone(),
                        metric: metric.into(),
                        baseline: Some(70.0),
                        observed: Some(70.0 + ((day % 5) as f64 - 2.0)),
                    });
                }
            }
            Ok(out)
        }

        async fn settlement_readings(
            &self,
            window: ObservationWindow,
            targets: &[String],
            _required_collected_after: OffsetDateTime,
            metrics: &[String],
        ) -> Result<Vec<Reading>, SourceError> {
            // Only trigger hard_errors on single-target per-pair fallback queries
            // so tests can exercise hard errors encountered AFTER earlier
            // stations have already failed in the fallback loop.
            if targets.len() == 1
                && let Some((station, _, kind)) =
                    self.hard_errors.iter().find(|(station, metric, _)| {
                        targets.contains(station) && metrics.contains(metric)
                    })
            {
                return Err(match *kind {
                    "unavailable" => SourceError::Unavailable(Box::new(std::io::Error::other(
                        "archive io failed",
                    ))),
                    "invalid_target" => SourceError::InvalidTarget {
                        target: station.clone(),
                        reason: "unknown station".into(),
                    },
                    "settlement_blocked" => {
                        SourceError::SettlementBlocked("unexpected settlement block".into())
                    }
                    other => panic!("unknown hard error kind: {other}"),
                });
            }
            if let Some((station, metric)) = self
                .missing_baselines
                .iter()
                .find(|(station, metric)| targets.contains(station) && metrics.contains(metric))
            {
                return Err(SourceError::BaselineUnavailable(format!(
                    "{station}/{metric}"
                )));
            }
            if self
                .rejected
                .iter()
                .any(|(station, metric)| targets.contains(station) && metrics.contains(metric))
            {
                return Err(SourceError::DataQuality {
                    rejected_reports: 1,
                    unverified_reports: 0,
                });
            }
            if let Some((_, _, reason)) = self
                .coverage_gaps
                .iter()
                .find(|(station, metric, _)| targets.contains(station) && metrics.contains(metric))
            {
                return Err(SourceError::Coverage(Box::new(AdjustedCoverageBlock(
                    reason.clone(),
                ))));
            }
            let mut rows = self.readings(window, targets).await?;
            rows.retain(|row| {
                !self
                    .absent_readings
                    .iter()
                    .any(|(station, metric)| station == &row.target && metric == &row.metric)
            });
            for row in &mut rows {
                if self
                    .missing_observations
                    .iter()
                    .any(|(station, metric)| station == &row.target && metric == &row.metric)
                {
                    row.observed = None;
                }
                if self
                    .nonfinite_baselines
                    .iter()
                    .any(|(station, metric)| station == &row.target && metric == &row.metric)
                {
                    row.baseline = Some(f64::NAN);
                }
            }
            let mut dupes = Vec::new();
            for row in &rows {
                if self
                    .duplicate_readings
                    .iter()
                    .any(|(station, metric)| station == &row.target && metric == &row.metric)
                {
                    dupes.push(row.clone());
                }
            }
            rows.extend(dupes);
            Ok(rows)
        }

        async fn planned_baselines(
            &self,
            _window: ObservationWindow,
            _targets: &[String],
        ) -> Result<Vec<PlannedBaseline>, SourceError> {
            Ok(self.planned.lock().unwrap().clone())
        }
    }

    #[tokio::test]
    async fn adjusted_readings_void_only_failed_pairs_at_one_station() {
        let mut event = event(2);
        event.locations = ["KAAA", "KBBB", "KCCC", "KDDD", "KEEE"]
            .map(String::from)
            .to_vec();
        event.metrics = vec!["m1".into(), "m2".into()];
        let window = ObservationWindow {
            start: event.start_observation_date,
            end: event.end_observation_date,
        };
        let mut source = StubSource::new();
        source.rejected.push(("KAAA".into(), "m1".into()));
        let readings = adjusted_readings(&source, &event, window, &[])
            .await
            .unwrap();
        assert_eq!(readings.len(), 9);
        assert!(
            readings
                .iter()
                .any(|r| r.target == "KAAA" && r.metric == "m2")
        );
        source.rejected.push(("KAAA".into(), "m2".into()));
        assert_eq!(
            adjusted_readings(&source, &event, window, &[])
                .await
                .unwrap()
                .len(),
            8
        );
        source.rejected.push(("KBBB".into(), "m1".into()));
        let err = adjusted_readings(&source, &event, window, &[])
            .await
            .unwrap_err();
        let SourceError::SettlementBlocked(message) = err else {
            panic!("expected SettlementBlocked, got {err:?}");
        };
        assert!(
            message.contains("KAAA (m1, m2: observation quality (1 rejected, 0 unverified))"),
            "{message}"
        );
        assert!(
            message.contains("KBBB (m1: observation quality (1 rejected, 0 unverified))"),
            "{message}"
        );
        assert!(!message.contains("KCCC"), "{message}");
    }

    #[tokio::test]
    async fn adjusted_readings_classify_and_name_all_incomplete_stations() {
        let mut event = event(2);
        event.locations = ["KAAA", "KBBB", "KCCC", "KDDD", "KEEE"]
            .map(String::from)
            .to_vec();
        event.metrics = vec!["m1".into(), "m2".into()];
        let window = ObservationWindow {
            start: event.start_observation_date,
            end: event.end_observation_date,
        };

        // 1) Coverage-only failures across 3 stations stay SourceError::Coverage
        //    and name every failing station (not just the first two), grouping
        //    identical reasons per station.
        let mut coverage_only = StubSource::new();
        coverage_only
            .coverage_gaps
            .push(("KAAA".into(), "m1".into(), "gap > 90m".into()));
        coverage_only
            .coverage_gaps
            .push(("KAAA".into(), "m2".into(), "gap > 90m".into()));
        coverage_only.coverage_gaps.push((
            "KBBB".into(),
            "m2".into(),
            "window end unchecked".into(),
        ));
        coverage_only
            .coverage_gaps
            .push(("KDDD".into(), "m1".into(), "gap > 4h".into()));
        let err = adjusted_readings(&coverage_only, &event, window, &[])
            .await
            .unwrap_err();
        let SourceError::Coverage(inner) = err else {
            panic!("expected Coverage, got {err:?}");
        };
        let message = inner.to_string();
        assert!(message.contains("KAAA (m1, m2: gap > 90m)"), "{message}");
        assert!(
            message.contains("KBBB (m2: window end unchecked)"),
            "{message}"
        );
        assert!(message.contains("KDDD (m1: gap > 4h)"), "{message}");
        assert!(!message.contains("KCCC"), "{message}");

        // 2) One permanent BaselineUnavailable + one Coverage station stays
        //    retryable as SourceError::Coverage so the event can still settle
        //    if the coverage station recovers.
        let mut one_baseline_one_coverage = StubSource::new();
        one_baseline_one_coverage
            .missing_baselines
            .push(("KAAA".into(), "m1".into()));
        one_baseline_one_coverage.coverage_gaps.push((
            "KBBB".into(),
            "m2".into(),
            "gap > 90m".into(),
        ));
        let err = adjusted_readings(&one_baseline_one_coverage, &event, window, &[])
            .await
            .unwrap_err();
        let SourceError::Coverage(inner) = err else {
            panic!("expected Coverage for 1 baseline + 1 coverage, got {err:?}");
        };
        let message = inner.to_string();
        assert!(
            message.contains("KAAA (m1: baseline unavailable (KAAA/m1))"),
            "{message}"
        );
        assert!(message.contains("KBBB (m2: gap > 90m)"), "{message}");

        // 3) Two BaselineUnavailable stations make settlement permanently
        //    impossible and return SourceError::BaselineUnavailable.
        let mut two_baselines = StubSource::new();
        two_baselines
            .missing_baselines
            .push(("KAAA".into(), "m1".into()));
        two_baselines
            .missing_baselines
            .push(("KBBB".into(), "m2".into()));
        let err = adjusted_readings(&two_baselines, &event, window, &[])
            .await
            .unwrap_err();
        let SourceError::BaselineUnavailable(detail) = err else {
            panic!("expected BaselineUnavailable, got {err:?}");
        };
        assert!(
            detail.contains("KAAA (m1: baseline unavailable (KAAA/m1))"),
            "{detail}"
        );
        assert!(
            detail.contains("KBBB (m2: baseline unavailable (KBBB/m2))"),
            "{detail}"
        );

        // 4) Coverage + DataQuality stays SettlementBlocked so operator review
        //    is not hidden behind source_coverage.
        let mut coverage_and_quality = StubSource::new();
        coverage_and_quality
            .coverage_gaps
            .push(("KAAA".into(), "m1".into(), "gap > 90m".into()));
        coverage_and_quality
            .rejected
            .push(("KBBB".into(), "m2".into()));
        let err = adjusted_readings(&coverage_and_quality, &event, window, &[])
            .await
            .unwrap_err();
        let SourceError::SettlementBlocked(message) = err else {
            panic!("expected SettlementBlocked for coverage + quality, got {err:?}");
        };
        assert!(message.contains("KAAA (m1: gap > 90m)"), "{message}");
        assert!(
            message.contains("KBBB (m2: observation quality (1 rejected, 0 unverified))"),
            "{message}"
        );

        // 5) Coverage + missing observation stays SettlementBlocked and names
        //    the missing observation explicitly.
        let mut coverage_and_missing = StubSource::new();
        coverage_and_missing
            .coverage_gaps
            .push(("KAAA".into(), "m1".into(), "gap > 90m".into()));
        coverage_and_missing
            .missing_observations
            .push(("KBBB".into(), "m2".into()));
        let err = adjusted_readings(&coverage_and_missing, &event, window, &[])
            .await
            .unwrap_err();
        let SourceError::SettlementBlocked(message) = err else {
            panic!("expected SettlementBlocked for coverage + missing, got {err:?}");
        };
        assert!(message.contains("KAAA (m1: gap > 90m)"), "{message}");
        assert!(
            message.contains("KBBB (m2: missing observation)"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn adjusted_readings_handle_missing_nonfinite_duplicates_and_hard_errors() {
        let mut event = event(2);
        event.locations = ["KAAA", "KBBB", "KCCC", "KDDD", "KEEE"]
            .map(String::from)
            .to_vec();
        event.metrics = vec!["m1".into(), "m2".into()];
        let window = ObservationWindow {
            start: event.start_observation_date,
            end: event.end_observation_date,
        };

        // 1) Non-finite baseline, both baseline+observation missing, and absent
        //    reading row each map to explicit reasons under SettlementBlocked.
        let mut missing_variants = StubSource::new();
        missing_variants
            .nonfinite_baselines
            .push(("KAAA".into(), "m1".into()));
        missing_variants
            .nonfinite_baselines
            .push(("KAAA".into(), "m2".into()));
        missing_variants
            .missing_observations
            .push(("KAAA".into(), "m2".into()));
        missing_variants
            .absent_readings
            .push(("KBBB".into(), "m1".into()));
        let err = adjusted_readings(&missing_variants, &event, window, &[])
            .await
            .unwrap_err();
        let SourceError::SettlementBlocked(message) = err else {
            panic!("expected SettlementBlocked, got {err:?}");
        };
        assert!(
            message.contains("KAAA (m1: missing baseline; m2: missing baseline and observation)"),
            "{message}"
        );
        assert!(message.contains("KBBB (m1: missing reading)"), "{message}");

        // 2) Duplicate reading on a later station is rejected even after two
        //    earlier stations already failed with coverage gaps.
        let mut duplicate = StubSource::new();
        duplicate
            .coverage_gaps
            .push(("KAAA".into(), "m1".into(), "gap > 90m".into()));
        duplicate
            .coverage_gaps
            .push(("KBBB".into(), "m1".into(), "gap > 90m".into()));
        duplicate
            .duplicate_readings
            .push(("KCCC".into(), "m2".into()));
        let err = adjusted_readings(&duplicate, &event, window, &[])
            .await
            .unwrap_err();
        let SourceError::SettlementBlocked(message) = err else {
            panic!("expected duplicate SettlementBlocked, got {err:?}");
        };
        assert_eq!(message, "duplicate reading for KCCC/m2");

        // 3) Unexpected hard errors (Unavailable, InvalidTarget, SettlementBlocked)
        //    on a later station propagate instead of being masked as Coverage.
        for kind in ["unavailable", "invalid_target", "settlement_blocked"] {
            let mut source = StubSource::new();
            source
                .coverage_gaps
                .push(("KAAA".into(), "m1".into(), "gap > 90m".into()));
            source
                .coverage_gaps
                .push(("KBBB".into(), "m1".into(), "gap > 90m".into()));
            source.hard_errors.push(("KCCC".into(), "m1".into(), kind));
            let err = adjusted_readings(&source, &event, window, &[])
                .await
                .unwrap_err();
            match (kind, err) {
                ("unavailable", SourceError::Unavailable(inner)) => {
                    assert!(inner.to_string().contains("archive io failed"), "{inner}");
                }
                ("invalid_target", SourceError::InvalidTarget { target, .. }) => {
                    assert_eq!(target, "KCCC");
                }
                ("settlement_blocked", SourceError::SettlementBlocked(msg)) => {
                    assert_eq!(msg, "unexpected settlement block");
                }
                (expected, got) => panic!("expected {expected}, got {got:?}"),
            }
        }
    }

    fn test_line(target: &str, metric: &str, lower: f64, upper: f64) -> Line {
        Line {
            target: target.into(),
            metric: metric.into(),
            lower,
            upper,
            level: lines::LineLevel::Station,
            window_hours: 24,
            windows: 10,
            over: 3,
            par: 4,
            under: 3,
            first_window: START - Duration::days(10),
            last_window: START - Duration::days(1),
            fitted_at: START,
        }
    }

    #[test]
    fn validate_lines_and_settlement_readings_reject_missing_entries() {
        let source = StubSource::new();
        let mut lines_event = event(2);
        lines_event.scoring_rules = ScoringRules::Lines;
        lines_event.locations = vec!["KAAA".into()];
        lines_event.metrics = vec!["m1".into()];
        let good_line = test_line("KAAA", "m1", -1.0, 1.0);
        // Single-target lines event checks target == line.target (kills == -> !=).
        assert!(validate_lines(&lines_event, &source, &[good_line]).is_ok());
        // Missing line fails (kills -> Ok(())).
        assert!(matches!(
            validate_lines(&lines_event, &source, &[]),
            Err(SourceError::SettlementBlocked(_))
        ));

        // validate_settlement_readings: single match with missing baseline fails (kills || -> &&).
        let bad_baseline = [Reading {
            target: "KAAA".into(),
            metric: "m1".into(),
            baseline: None,
            observed: Some(70.0),
        }];
        assert!(matches!(
            validate_settlement_readings(&lines_event, &bad_baseline),
            Err(SourceError::SettlementBlocked(_))
        ));
        let ok_reading = [Reading {
            target: "KAAA".into(),
            metric: "m1".into(),
            baseline: Some(70.0),
            observed: Some(72.0),
        }];
        assert!(validate_settlement_readings(&lines_event, &ok_reading).is_ok());
    }

    #[tokio::test]
    async fn oracle_key_check_publication_line_pass_baselines_and_etl_bookkeeping() {
        let dir = tempfile::tempdir().unwrap();
        let (db, writer) = Database::open(dir.path()).await.unwrap();
        let shutdown = CancellationToken::new();
        let writer = tokio::spawn(writer.run(shutdown.clone()));

        let now = Arc::new(Mutex::new(datetime!(2030-01-10 12:00 UTC)));
        let clock: Clock = {
            let now = now.clone();
            Arc::new(move || *now.lock().unwrap())
        };
        let source = Arc::new(StubSource::new());
        let sources = Sources::new(source.clone(), []);
        let key_path = dir.path().join("oracle.pem");

        // Opening twice with the same key succeeds (kills stored != own_key -> true);
        // opening with a different key fails with KeyMismatch.
        let oracle = Oracle::new(db.clone(), sources.clone(), &key_path, clock.clone())
            .await
            .unwrap();
        assert!(
            Oracle::new(db.clone(), sources.clone(), &key_path, clock.clone())
                .await
                .is_ok()
        );
        let other_key = dir.path().join("other.pem");
        assert!(matches!(
            Oracle::new(db.clone(), sources.clone(), &other_key, clock.clone()).await,
            Err(Error::KeyMismatch { .. })
        ));

        // with_publication rejects own key and accepts a separate key; publication() returns Some.
        let own_nostr = NostrPublicKey::from_byte_array(oracle.key.x_only_public_key().serialize());
        let same_pub = Publication {
            relays: vec!["wss://relay.example.com".into()],
            public_key: own_nostr,
            wake: Arc::new(tokio::sync::Notify::new()),
        };
        let oracle = match oracle.with_publication(same_pub) {
            Err(Error::SharedPublishingKey) => {
                Oracle::new(db.clone(), sources.clone(), &key_path, clock.clone())
                    .await
                    .unwrap()
            }
            Ok(_) => panic!("must reject shared publishing key"),
            Err(other) => panic!("unexpected error: {other}"),
        };
        let relays = vec!["wss://relay.example.com".into()];
        let pub_keys = nostr::key::Keys::generate();
        let mut oracle = oracle
            .with_publication(Publication {
                relays: relays.clone(),
                public_key: pub_keys.public_key(),
                wake: Arc::new(tokio::sync::Notify::new()),
            })
            .unwrap();
        assert_eq!(oracle.publication().unwrap().relays, relays);

        // run_line_pass accumulates windows, pairs, and lines across sources.
        oracle.lines = LineSettings {
            lookback_days: 5,
            min_windows: 3,
            window_hours: vec![24],
            settle_after: Duration::hours(3),
            windows_per_pass: 4,
            targets_per_query: 10,
        };
        let line_pass = oracle.run_line_pass().await;
        assert_eq!(line_pass.windows, 4);
        assert_eq!(line_pass.pairs, 16);
        assert!(line_pass.lines >= 4);

        // require_baselines rejects event creation when a scored pair has no baseline.
        let coord = nostr::key::Keys::generate();
        let base_start = datetime!(2030-01-11 00:00 UTC);
        let make_create = |start: OffsetDateTime, rules: Option<ScoringRules>| CreateEvent {
            id: Uuid::now_v7(),
            start_observation_date: start,
            end_observation_date: start + Duration::hours(24),
            signing_date: start + Duration::hours(26),
            source: Some("stub".into()),
            locations: vec!["KAAA".into()],
            number_of_values_per_entry: 1,
            total_allowed_entries: 2,
            number_of_places_win: 1,
            scoring_fields: Some(vec!["m1".into()]),
            unlisted: false,
            scoring_rules: rules,
            lines_from_event: None,
            streak: None,
        };
        *source.planned.lock().unwrap() = vec![PlannedBaseline {
            target: "KAAA".into(),
            metric: "m1".into(),
            value: None,
            reason: Some("no forecast".into()),
        }];
        assert!(matches!(
            oracle
                .create_event(coord.public_key(), make_create(base_start, None))
                .await,
            Err(Error::InvalidEvent(EventRejection::BaselineUnavailable(_)))
        ));
        source.planned.lock().unwrap().clear();

        // Creating an event with publication enabled queues an Announced row (kills queue_publication -> ()).
        let created = oracle
            .create_event(coord.public_key(), make_create(base_start, None))
            .await
            .unwrap();
        assert_eq!(db.publication_backlog(&relays).await.unwrap(), 1);

        // Add entries helper.
        let add_two_entries = |ev_id: Uuid| {
            let db = db.clone();
            async move {
                let mk = || crate::events::Entry {
                    id: Uuid::now_v7(),
                    event_id: ev_id,
                    picks: vec![scoring::Pick {
                        target: "KAAA".into(),
                        metric: "m1".into(),
                        prediction: crate::events::ValueOptions::Par,
                        captain: false,
                    }],
                    score: None,
                    base_score: None,
                };
                assert!(db.add_event_entries(ev_id, vec![mk(), mk()]).await.unwrap());
            }
        };

        // Create three events for overdue_events & ETL summary testing:
        // 1) unsettleable_ev (past signing, with entries, BASELINE_UNAVAILABLE block)
        // 2) awaiting_ev (past signing, with entries, no block)
        // 3) empty_overdue_ev (past signing, 0 entries)
        // 4) future_ev (future signing, with entries)
        let unsettleable_ev = created;
        add_two_entries(unsettleable_ev.id).await;
        let awaiting_ev = oracle
            .create_event(coord.public_key(), make_create(base_start, None))
            .await
            .unwrap();
        add_two_entries(awaiting_ev.id).await;
        let _empty_overdue_ev = oracle
            .create_event(coord.public_key(), make_create(base_start, None))
            .await
            .unwrap();
        let future_ev = oracle
            .create_event(
                coord.public_key(),
                make_create(base_start + Duration::days(3), None),
            )
            .await
            .unwrap();
        add_two_entries(future_ev.id).await;

        let signing = unsettleable_ev.signing_date;
        db.set_settlement_block(
            unsettleable_ev.id,
            SettlementBlock {
                code: BASELINE_UNAVAILABLE.into(),
                message: "no baseline".into(),
                checked_at: signing,
            },
            true,
        )
        .await
        .unwrap();

        // Advance clock just past signing_date; set_latest_collection before signing_date.
        let check_time = signing + Duration::minutes(10);
        *now.lock().unwrap() = check_time;
        oracle.set_latest_collection(Some(signing - Duration::hours(1)));

        // overdue_events returns ONLY overdue events with entries (unsettleable_ev and awaiting_ev).
        let overdue = oracle.overdue_events().await.unwrap();
        let overdue_ids: HashSet<Uuid> = overdue.iter().map(|e| e.id).collect();
        assert_eq!(overdue_ids.len(), 2);
        assert!(overdue_ids.contains(&unsettleable_ev.id));
        assert!(overdue_ids.contains(&awaiting_ev.id));

        // etl_data counts skipped_unsettleable and awaiting_collection, and notes awaiting block.
        let summary = oracle.etl_data(1).await.unwrap();
        assert_eq!(summary.skipped_unsettleable, 1);
        assert_eq!(summary.awaiting_collection, 1);
        let awaiting_block = db
            .settlement_blocks(&[awaiting_ev.id])
            .await
            .unwrap()
            .remove(&awaiting_ev.id)
            .expect("awaiting_collection block recorded");
        assert_eq!(awaiting_block.code, AWAITING_COLLECTION);

        // note_awaiting_collection keeps an existing block at checked_at >= signing_date,
        // and replaces one with checked_at < signing_date.
        let awaiting_record = db.get_event(awaiting_ev.id).await.unwrap().unwrap();
        let at_signing = SettlementBlock {
            code: "incomplete_readings".into(),
            message: "keep me".into(),
            checked_at: signing,
        };
        db.set_settlement_block(awaiting_ev.id, at_signing.clone(), false)
            .await
            .unwrap();
        oracle
            .note_awaiting_collection(&awaiting_record, Some(&at_signing))
            .await;
        assert_eq!(
            db.settlement_blocks(&[awaiting_ev.id])
                .await
                .unwrap()
                .get(&awaiting_ev.id)
                .unwrap()
                .code,
            "incomplete_readings"
        );
        let before_signing = SettlementBlock {
            code: "incomplete_readings".into(),
            message: "replace me".into(),
            checked_at: signing - Duration::SECOND,
        };
        oracle
            .note_awaiting_collection(&awaiting_record, Some(&before_signing))
            .await;
        assert_eq!(
            db.settlement_blocks(&[awaiting_ev.id])
                .await
                .unwrap()
                .get(&awaiting_ev.id)
                .unwrap()
                .code,
            AWAITING_COLLECTION
        );

        // next_attempt covers every branch and boundary.
        let target_id = Uuid::now_v7();
        let generic_block = SettlementBlock {
            code: "source_unavailable".into(),
            message: "err".into(),
            checked_at: signing,
        };
        assert_eq!(
            oracle.next_attempt(target_id, signing, &awaiting_block),
            NextAttempt::NextCollection
        );
        assert_eq!(
            oracle.next_attempt(target_id, signing, &generic_block),
            NextAttempt::At(signing + retry_delay(1))
        );
        let fail_at = signing + Duration::minutes(5);
        oracle.etl_memory().failures.insert(
            target_id,
            Failure {
                count: 2,
                at: fail_at,
                coverage: true,
                collection: Some(signing),
            },
        );
        // Before settling deadline with collection + coverage => NextCollection.
        *now.lock().unwrap() = signing + COLLECTION_SETTLING - Duration::SECOND;
        oracle.set_latest_collection(Some(signing));
        assert_eq!(
            oracle.next_attempt(target_id, signing, &generic_block),
            NextAttempt::NextCollection
        );
        // At exact settling deadline => At(fail_at + retry_delay(2)).
        *now.lock().unwrap() = signing + COLLECTION_SETTLING;
        assert_eq!(
            oracle.next_attempt(target_id, signing, &generic_block),
            NextAttempt::At(fail_at + retry_delay(2))
        );
        // After settling deadline => At(...).
        *now.lock().unwrap() = signing + COLLECTION_SETTLING + Duration::hours(1);
        assert_eq!(
            oracle.next_attempt(target_id, signing, &generic_block),
            NextAttempt::At(fail_at + retry_delay(2))
        );
        // Without collection => At(...).
        *now.lock().unwrap() = signing + Duration::minutes(10);
        oracle.set_latest_collection(None);
        assert_eq!(
            oracle.next_attempt(target_id, signing, &generic_block),
            NextAttempt::At(fail_at + retry_delay(2))
        );
        // With collection but coverage == false => At(...).
        oracle.set_latest_collection(Some(signing));
        oracle
            .etl_memory()
            .failures
            .get_mut(&target_id)
            .unwrap()
            .coverage = false;
        assert_eq!(
            oracle.next_attempt(target_id, signing, &generic_block),
            NextAttempt::At(fail_at + retry_delay(2))
        );

        // forget_all_but drops absent ids and keeps present ones.
        let kept_id = Uuid::now_v7();
        {
            let mut mem = oracle.etl_memory();
            mem.refreshed.insert(kept_id, check_time);
            mem.refreshed.insert(target_id, check_time);
            mem.failures.insert(
                kept_id,
                Failure {
                    count: 1,
                    at: check_time,
                    coverage: false,
                    collection: None,
                },
            );
        }
        oracle.forget_all_but(&[kept_id]);
        {
            let mem = oracle.etl_memory();
            assert!(mem.refreshed.contains_key(&kept_id));
            assert!(!mem.refreshed.contains_key(&target_id));
            assert!(mem.failures.contains_key(&kept_id));
            assert!(!mem.failures.contains_key(&target_id));
        }

        // step_for ignores AWAITING_COLLECTION as a failure backoff, but honors other blocks.
        *now.lock().unwrap() = signing + Duration::minutes(10);
        oracle.set_latest_collection(Some(signing + Duration::minutes(1)));
        let fresh_awaiting = SettlementBlock {
            code: AWAITING_COLLECTION.into(),
            message: "waiting".into(),
            checked_at: signing + Duration::minutes(10),
        };
        let fresh_error = SettlementBlock {
            code: "source_unavailable".into(),
            message: "err".into(),
            checked_at: signing + Duration::minutes(10),
        };
        assert_eq!(
            oracle.step_for(&awaiting_record, Some(&fresh_awaiting)),
            Step::Read
        );
        assert_eq!(
            oracle.step_for(&awaiting_record, Some(&fresh_error)),
            Step::SkipBackedOff
        );

        // process_event records BASELINE_UNAVAILABLE when source returns BaselineUnavailable.
        source
            .fail_baseline_unavailable
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = oracle.process_event(awaiting_record.clone()).await;
        assert_eq!(
            db.settlement_blocks(&[awaiting_record.id])
                .await
                .unwrap()
                .get(&awaiting_record.id)
                .unwrap()
                .code,
            BASELINE_UNAVAILABLE
        );
        source
            .fail_baseline_unavailable
            .store(false, std::sync::atomic::Ordering::SeqCst);

        // refresh_event with ScoringRules::Lines looks up the exact (target, metric) line.
        // Readings on 2030-01-12 (day % 5 == 0 -> miss = -2.0? Use custom start so miss is known).
        let lines_start = datetime!(2030-01-14 00:00 UTC);
        // day = 2030-01-14 / 86400 -> compute exact miss from the same formula as StubSource:
        let miss = ((lines_start.unix_timestamp() / 86_400 % 5) as f64) - 2.0;
        let lines_ev_id = Uuid::now_v7();
        let mut lines_new = NewEvent::build(
            CreateEvent {
                id: lines_ev_id,
                start_observation_date: lines_start,
                end_observation_date: lines_start + Duration::hours(24),
                signing_date: lines_start + Duration::hours(26),
                source: Some("stub".into()),
                locations: vec!["KAAA".into(), "KBBB".into()],
                number_of_values_per_entry: 2,
                total_allowed_entries: 2,
                number_of_places_win: 1,
                scoring_fields: Some(vec!["m1".into(), "m2".into()]),
                unlisted: false,
                scoring_rules: Some(ScoringRules::Lines),
                lines_from_event: None,
                streak: None,
            },
            &sources,
            &oracle.key,
            coord.public_key(),
        )
        .unwrap();
        // (KAAA, m1): miss is inside [-10, 10] -> Par; (KBBB, m1): miss is above [-10, miss - 1] -> Over.
        lines_new.lines = vec![
            test_line("KAAA", "m1", miss - 10.0, miss + 10.0),
            test_line("KAAA", "m2", miss - 10.0, miss - 1.0),
            test_line("KBBB", "m1", miss - 10.0, miss - 1.0),
            test_line("KBBB", "m2", miss - 10.0, miss + 10.0),
        ];
        db.add_event(&lines_new).await.unwrap();
        let entry1 = crate::events::Entry {
            id: Uuid::now_v7(),
            event_id: lines_ev_id,
            picks: vec![
                scoring::Pick {
                    target: "KAAA".into(),
                    metric: "m1".into(),
                    prediction: crate::events::ValueOptions::Par,
                    captain: false,
                },
                scoring::Pick {
                    target: "KBBB".into(),
                    metric: "m1".into(),
                    prediction: crate::events::ValueOptions::Over,
                    captain: false,
                },
            ],
            score: None,
            base_score: None,
        };
        let entry2 = crate::events::Entry {
            id: Uuid::now_v7(),
            event_id: lines_ev_id,
            picks: vec![
                scoring::Pick {
                    target: "KAAA".into(),
                    metric: "m2".into(),
                    prediction: crate::events::ValueOptions::Under,
                    captain: false,
                },
                scoring::Pick {
                    target: "KBBB".into(),
                    metric: "m2".into(),
                    prediction: crate::events::ValueOptions::Under,
                    captain: false,
                },
            ],
            score: None,
            base_score: None,
        };
        db.add_event_entries(lines_ev_id, vec![entry1.clone(), entry2])
            .await
            .unwrap();
        *now.lock().unwrap() = lines_start + Duration::hours(12);
        let lines_record = db.get_event(lines_ev_id).await.unwrap().unwrap();
        oracle.refresh_event(&lines_record).await.unwrap();
        let scored_entry1 = db
            .event_entry(lines_ev_id, entry1.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            scored_entry1.base_score,
            Some((2 * scoring::LINE_POINTS) as i64)
        );

        shutdown.cancel();
        writer.await.unwrap().unwrap();
    }
}
