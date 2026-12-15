//! Event storage on SQLite, wired onto [`sole_writer`].
//!
//! Pure SQL lives in [`events`], [`lines`], and [`publication`]; this module
//! wires those stores onto [`sole_writer::Database`] with `#[sole_writer::write]`
//! and exposes the application [`Database`] facade plus [`DatabaseWriter`].

use std::{collections::HashMap, future::Future, path::Path, sync::Arc, time::Duration};

use anyhow::{Context, Result};
use dlctix::{EventLockingConditions, musig2::secp256k1::XOnlyPublicKey, secp::MaybeScalar};
use log::info;
use sole_writer::{NoopObserver, OpenOptions};
use sqlx::migrate::Migrator;
use time::OffsetDateTime;
use uuid::Uuid;

pub use sole_writer::{WriteError, Writer as DatabaseWriter, is_sqlite_busy};

use crate::{
    events::{
        Entry, EventCounts, EventListQuery, EventRecord, NewEvent, SettlementBlock,
        StreakRoundPick, StreakRoundRecord, SubmitStreakPick,
    },
    lines::{Line, LinePair},
    publication::Stage,
    scoring::{StreakPickOutcome, StreakStanding},
    sources::Reading,
};

mod events;
mod lines;
mod publication;
#[cfg(test)]
mod tests;

pub use events::{SubmitEntriesOutcome, SubmitStreakPickOutcome};
pub use publication::DuePublication;

use events::{EventInsert, EventStore, SettleStoreError};
use lines::LineStore;
use publication::PublicationStore;

static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

/// File name inside the event directory. Litestream and the Helm chart refer
/// to this path, so keep it stable.
pub const DATABASE_FILE: &str = "events.sqlite";
pub const WRITE_QUEUE_CAPACITY: usize = 64;
const READER_CONNECTIONS: u32 = 4;
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Result of finalization, including an admitted operation that crossed expiry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettlementOutcome {
    Attested,
    Unchanged,
    Expired,
}

/// Events waiting for the oracle's attestation; see
/// [`Database::awaiting_attestation`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AwaitingAttestation {
    pub count: usize,
    /// Unsigned events with entries past their DLC expiry.
    pub expired: usize,
    pub oldest_signing_date: Option<OffsetDateTime>,
    /// Events among `count` whose latest check failed because the published
    /// observations do not cover their window, or because a scored metric
    /// has no baseline.
    pub blocked_on_source_coverage: usize,
    /// Events among `blocked_on_source_coverage` without a baseline: they
    /// can never be attested.
    pub unsettleable: usize,
    /// The earliest signing date among the events in `count` that do not
    /// wait on observations.
    pub oldest_attestable_signing_date: Option<OffsetDateTime>,
}

/// Scores for one entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntryScore {
    pub id: Uuid,
    pub total_score: i64,
    pub base_score: i64,
}

#[derive(Debug)]
enum SettleWriteError {
    Store(SettleStoreError),
    Write(WriteError),
}

impl From<SettleStoreError> for SettleWriteError {
    fn from(error: SettleStoreError) -> Self {
        Self::Store(error)
    }
}

impl From<WriteError> for SettleWriteError {
    fn from(error: WriteError) -> Self {
        Self::Write(error)
    }
}

/// Read access and write admission. Clones share one queue and one writer.
#[derive(Clone)]
pub struct Database {
    db: sole_writer::Database,
    events: EventStore,
    lines: LineStore,
    publications: PublicationStore,
}

impl Database {
    /// Opens or creates `<directory>/events.sqlite`, applies migrations, and
    /// returns the shared handle with its writer.
    pub async fn open(directory: &Path) -> Result<(Self, DatabaseWriter)> {
        Self::open_with_capacity(directory, WRITE_QUEUE_CAPACITY).await
    }

    pub(crate) async fn open_with_capacity(
        directory: &Path,
        capacity: usize,
    ) -> Result<(Self, DatabaseWriter)> {
        let path = directory.join(DATABASE_FILE);
        let options = OpenOptions::new(&path, capacity)
            .reader_max_connections(READER_CONNECTIONS)
            .lock_wait(BUSY_TIMEOUT);
        let (db, writer) = sole_writer::Database::open(
            options,
            async |conn| {
                MIGRATOR
                    .run_direct(None, conn, false)
                    .await
                    .context("apply SQLite migrations")?;
                Ok(())
            },
            Arc::new(NoopObserver),
        )
        .await
        .with_context(|| format!("open SQLite database at {}", path.display()))?;
        info!("SQLite event database ready at {}", path.display());
        Ok((
            Self {
                db,
                events: EventStore,
                lines: LineStore,
                publications: PublicationStore,
            },
            writer,
        ))
    }

    /// Stops reporting readiness before HTTP drains so load balancers stop
    /// routing new requests here.
    pub fn stop_readiness(&self) {
        self.db.stop_readiness();
    }

    pub fn is_writer_available(&self) -> bool {
        !self.db.mutations().is_closed()
    }

    /// Readiness: the writer accepts commands and the dedicated health
    /// connection answers a read.
    pub async fn is_ready(&self) -> bool {
        self.is_writer_available() && self.db.is_ready().await
    }

    /// Background producers (the ETL, line pass, and Nostr publisher) are
    /// already bounded, so they wait for queue capacity instead of dropping
    /// work they computed. `WriteError::Unavailable` means nothing was
    /// admitted, so retrying while the writer is still open is safe.
    async fn retry_while_open<T, F, Fut>(&self, mut attempt: F) -> Result<T, WriteError>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, WriteError>>,
    {
        let mut delay = Duration::from_millis(5);
        loop {
            match attempt().await {
                Err(WriteError::Unavailable) if self.is_writer_available() => {
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_millis(50));
                }
                other => return other,
            }
        }
    }

    /// Atomically claim a verified request across restarts and serving processes.
    #[sole_writer::write(conn, now)]
    pub async fn claim_auth_event(
        &self,
        id: String,
        expires_at: i64,
        capacity: i64,
    ) -> Result<bool, WriteError> {
        self.events
            .claim_auth_event(conn, &id, expires_at, capacity, now)
            .await
    }

    pub async fn add_oracle_metadata(&self, pubkey: XOnlyPublicKey) -> Result<(), WriteError> {
        self.add_oracle_metadata_bytes(pubkey.serialize().to_vec())
            .await
    }

    #[sole_writer::write(conn)]
    async fn add_oracle_metadata_bytes(&self, pubkey_bytes: Vec<u8>) -> Result<(), WriteError> {
        self.events.add_oracle_metadata(conn, &pubkey_bytes).await
    }

    pub async fn get_stored_public_key(&self) -> Result<Option<XOnlyPublicKey>, sqlx::Error> {
        self.events.get_stored_public_key(self.db.readers()).await
    }

    /// Stores a new event with its lines and (for streak events) round schedule, together.
    pub async fn add_event(&self, event: &NewEvent) -> Result<(), WriteError> {
        let row = EventInsert::encode(event)?;
        let lines = event.lines.clone();
        let rounds = event.rounds.clone();
        self.insert_event(row, lines, rounds).await
    }

    #[sole_writer::write(conn)]
    async fn insert_event(
        &self,
        row: EventInsert,
        lines: Vec<Line>,
        rounds: Vec<StreakRoundRecord>,
    ) -> Result<(), WriteError> {
        self.events.add_event(conn, &row, &lines, &rounds).await
    }

    /// Freezes lines for a Streak round once it opens (idempotent via INSERT OR IGNORE).
    pub async fn store_round_lines(
        &self,
        event_id: Uuid,
        round_number: u32,
        lines: Vec<Line>,
    ) -> Result<(), WriteError> {
        self.retry_while_open(|| self.store_round_lines_once(event_id, round_number, lines.clone()))
            .await
    }

    #[sole_writer::write(conn)]
    async fn store_round_lines_once(
        &self,
        event_id: Uuid,
        round_number: u32,
        lines: Vec<Line>,
    ) -> Result<(), WriteError> {
        self.events
            .store_round_lines(conn, event_id, round_number, &lines)
            .await
    }

    /// Atomically submits or updates an entry's pick for a Streak round.
    #[sole_writer::write(conn)]
    pub async fn submit_streak_pick(
        &self,
        event_id: Uuid,
        round_number: u32,
        coordinator_pubkey: String,
        pick: SubmitStreakPick,
        clock: crate::oracle::Clock,
    ) -> Result<SubmitStreakPickOutcome, WriteError> {
        self.events
            .submit_streak_pick(
                conn,
                event_id,
                round_number,
                &coordinator_pubkey,
                &pick,
                (clock)(),
            )
            .await
    }

    pub async fn event_rounds(
        &self,
        event_id: Uuid,
    ) -> Result<Vec<StreakRoundRecord>, sqlx::Error> {
        self.events.event_rounds(self.db.readers(), event_id).await
    }

    pub async fn round_lines(
        &self,
        event_id: Uuid,
    ) -> Result<HashMap<u32, Vec<Line>>, sqlx::Error> {
        self.events.round_lines(self.db.readers(), event_id).await
    }

    pub async fn round_picks(
        &self,
        event_id: Uuid,
    ) -> Result<HashMap<u32, Vec<StreakRoundPick>>, sqlx::Error> {
        self.events.round_picks(self.db.readers(), event_id).await
    }

    pub async fn round_readings(
        &self,
        event_id: Uuid,
    ) -> Result<HashMap<u32, Vec<Reading>>, sqlx::Error> {
        self.events
            .round_readings(self.db.readers(), event_id)
            .await
    }

    pub async fn streak_standings(
        &self,
        event_id: Uuid,
    ) -> Result<Vec<StreakStanding>, sqlx::Error> {
        self.events
            .streak_standings(self.db.readers(), event_id)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn settle_streak_round(
        &self,
        event_id: Uuid,
        round_number: u32,
        settled_at: OffsetDateTime,
        readings: Vec<Reading>,
        pick_results: Vec<(Uuid, StreakPickOutcome, u64)>,
        standings: Vec<StreakStanding>,
        scores: Vec<EntryScore>,
    ) -> Result<bool, WriteError> {
        self.retry_while_open(|| {
            self.settle_streak_round_once(
                event_id,
                round_number,
                settled_at,
                readings.clone(),
                pick_results.clone(),
                standings.clone(),
                scores.clone(),
            )
        })
        .await
    }

    #[sole_writer::write(conn)]
    #[allow(clippy::too_many_arguments)]
    async fn settle_streak_round_once(
        &self,
        event_id: Uuid,
        round_number: u32,
        settled_at: OffsetDateTime,
        readings: Vec<Reading>,
        pick_results: Vec<(Uuid, StreakPickOutcome, u64)>,
        standings: Vec<StreakStanding>,
        scores: Vec<EntryScore>,
    ) -> Result<bool, WriteError> {
        self.events
            .settle_streak_round(
                conn,
                event_id,
                round_number,
                settled_at,
                &readings,
                &pick_results,
                &standings,
                &scores,
            )
            .await
    }

    /// Lines of each of `event_ids` that has them, in target and metric order.
    pub async fn event_lines(
        &self,
        event_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<Line>>, sqlx::Error> {
        self.events.event_lines(self.db.readers(), event_ids).await
    }

    /// Stores a full set of entries after re-checking event ownership,
    /// closure (`end_observation_date`, `attestation`, `settled_without_entries_at`),
    /// entry count, and absence of existing entries atomically inside the write transaction.
    #[sole_writer::write(conn)]
    pub async fn submit_event_entries(
        &self,
        event_id: Uuid,
        coordinator_pubkey: String,
        entries: Vec<Entry>,
        opening_picks: Vec<SubmitStreakPick>,
        clock: crate::oracle::Clock,
    ) -> Result<SubmitEntriesOutcome, WriteError> {
        self.events
            .submit_event_entries(
                conn,
                event_id,
                &coordinator_pubkey,
                (clock)(),
                &entries,
                &opening_picks,
            )
            .await
    }

    /// Stores a full set of entries. Returns `false`, writing nothing, when
    /// the event already has entries: submission is all at once, and the
    /// check runs inside the write so concurrent submissions cannot both win.
    #[sole_writer::write(conn)]
    pub async fn add_event_entries(
        &self,
        event_id: Uuid,
        entries: Vec<Entry>,
    ) -> Result<bool, WriteError> {
        self.events
            .add_event_entries(conn, event_id, &entries)
            .await
    }

    pub async fn get_event(&self, id: Uuid) -> Result<Option<EventRecord>, sqlx::Error> {
        self.events.get_event(self.db.readers(), id).await
    }

    /// Newest events first. `ids`, when not empty, restricts the list.
    pub async fn list_events(
        &self,
        ids: &[Uuid],
        limit: usize,
    ) -> Result<Vec<EventRecord>, sqlx::Error> {
        self.events.list_events(self.db.readers(), ids, limit).await
    }

    /// A page of the UI's events list, newest first. Unlisted events and
    /// the status are filtered here, before the limit.
    pub async fn event_page(
        &self,
        query: &EventListQuery,
        now: OffsetDateTime,
    ) -> Result<Vec<EventRecord>, sqlx::Error> {
        self.events.event_page(self.db.readers(), query, now).await
    }

    /// Events by status, with or without unlisted events, and the number of
    /// unlisted events either way. A finished event without entries is never
    /// attested, so it is counted apart rather than as completed.
    pub async fn event_counts(
        &self,
        include_unlisted: bool,
        now: OffsetDateTime,
    ) -> Result<EventCounts, sqlx::Error> {
        self.events
            .event_counts(self.db.readers(), include_unlisted, now)
            .await
    }

    /// Events, listed or not, whose observation window has ended and that
    /// have entries but no attestation yet, with the earliest signing date
    /// among them.
    pub async fn awaiting_attestation(
        &self,
        now: OffsetDateTime,
    ) -> Result<AwaitingAttestation, sqlx::Error> {
        self.events
            .awaiting_attestation(self.db.readers(), now)
            .await
    }

    /// Unsigned events the ETL still has work for.
    pub async fn events_to_settle(
        &self,
        now: OffsetDateTime,
    ) -> Result<Vec<EventRecord>, sqlx::Error> {
        self.events.events_to_settle(self.db.readers(), now).await
    }

    pub async fn event_announcement(
        &self,
        id: Uuid,
    ) -> Result<Option<EventLockingConditions>, sqlx::Error> {
        self.events.event_announcement(self.db.readers(), id).await
    }

    /// Entries in id order: entry `i` is outcome index `i`.
    pub async fn event_entries(&self, event_id: Uuid) -> Result<Vec<Entry>, sqlx::Error> {
        self.events.entries(self.db.readers(), event_id, None).await
    }

    pub async fn event_entry(
        &self,
        event_id: Uuid,
        entry_id: Uuid,
    ) -> Result<Option<Entry>, sqlx::Error> {
        Ok(self
            .events
            .entries(self.db.readers(), event_id, Some(entry_id))
            .await?
            .pop())
    }

    /// Latest failed checks for unsigned events. Signed history has no mutable
    /// settlement state, even if a pre-signing failure was recorded earlier.
    pub async fn settlement_blocks(
        &self,
        event_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, SettlementBlock>, sqlx::Error> {
        self.events
            .settlement_blocks(self.db.readers(), event_ids)
            .await
    }

    /// Records a failure through the same single writer as event processing.
    /// A signed event cannot acquire or overwrite a blocked reason.
    pub async fn set_settlement_block(
        &self,
        event_id: Uuid,
        block: SettlementBlock,
        source_coverage: bool,
    ) -> Result<(), WriteError> {
        let block = Arc::new(block);
        self.retry_while_open(|| {
            self.set_settlement_block_once(event_id, Arc::clone(&block), source_coverage)
        })
        .await
    }

    #[sole_writer::write(conn)]
    async fn set_settlement_block_once(
        &self,
        event_id: Uuid,
        block: Arc<SettlementBlock>,
        source_coverage: bool,
    ) -> Result<(), WriteError> {
        self.events
            .set_settlement_block(conn, event_id, &block, source_coverage)
            .await
    }

    /// Closes an unsigned event that has no entries, and so no outcome to
    /// sign, and drops its blocked reason. False when the event has entries,
    /// is signed, or was already settled this way.
    pub async fn settle_without_entries(
        &self,
        event_id: Uuid,
        at: OffsetDateTime,
    ) -> Result<bool, WriteError> {
        self.retry_while_open(|| self.settle_without_entries_once(event_id, at))
            .await
    }

    #[sole_writer::write(conn)]
    async fn settle_without_entries_once(
        &self,
        event_id: Uuid,
        at: OffsetDateTime,
    ) -> Result<bool, WriteError> {
        self.events.settle_without_entries(conn, event_id, at).await
    }

    /// Takes or renews the lease on `name` for `ttl`. False while another
    /// process holds it; an expired or released lease passes to `holder`.
    pub async fn take_lease(
        &self,
        name: &str,
        holder: &str,
        ttl: Duration,
    ) -> Result<bool, WriteError> {
        let name: Arc<str> = Arc::from(name);
        let holder: Arc<str> = Arc::from(holder);
        self.retry_while_open(|| self.take_lease_once(Arc::clone(&name), Arc::clone(&holder), ttl))
            .await
    }

    #[sole_writer::write(conn, now)]
    async fn take_lease_once(
        &self,
        name: Arc<str>,
        holder: Arc<str>,
        ttl: Duration,
    ) -> Result<bool, WriteError> {
        let now_ms = (now.unix_timestamp_nanos() / 1_000_000) as i64;
        let ttl_ms = i64::try_from(ttl.as_millis()).unwrap_or(i64::MAX);
        let expires_at_ms = now_ms.saturating_add(ttl_ms);
        Ok(self
            .events
            .take_lease(conn, &name, &holder, now_ms, expires_at_ms)
            .await?)
    }

    /// Hands the lease on `name` over at once, if `holder` holds it.
    pub async fn release_lease(&self, name: &str, holder: &str) -> Result<(), WriteError> {
        let name: Arc<str> = Arc::from(name);
        let holder: Arc<str> = Arc::from(holder);
        self.retry_while_open(|| self.release_lease_once(Arc::clone(&name), Arc::clone(&holder)))
            .await
    }

    #[sole_writer::write(conn)]
    async fn release_lease_once(&self, name: Arc<str>, holder: Arc<str>) -> Result<(), WriteError> {
        self.events.release_lease(conn, &name, &holder).await
    }

    /// Creates signed fixtures for database tests. Production finalization
    /// must use `settle_event` so evidence and signature cannot diverge.
    #[cfg(test)]
    async fn record_attestation(
        &self,
        event_id: Uuid,
        attestation: MaybeScalar,
    ) -> Result<bool, WriteError> {
        let attestation: Arc<[u8]> = Arc::from(attestation.serialize().to_vec());
        self.retry_while_open(|| self.record_attestation_once(event_id, Arc::clone(&attestation)))
            .await
    }

    #[cfg(test)]
    #[sole_writer::write(conn)]
    async fn record_attestation_once(
        &self,
        event_id: Uuid,
        attestation: Arc<[u8]>,
    ) -> Result<bool, WriteError> {
        self.events
            .record_attestation(conn, event_id, &attestation)
            .await
    }

    /// Finalizes the readings, all entry scores, and attestation together.
    /// Competing or delayed workers cannot change an already signed event.
    pub async fn settle_event(
        &self,
        event_id: Uuid,
        readings: Vec<Reading>,
        scores: Vec<EntryScore>,
        attestation: MaybeScalar,
        clock: crate::oracle::Clock,
    ) -> Result<SettlementOutcome, WriteError> {
        let readings = Arc::new(readings);
        let scores = Arc::new(scores);
        let attestation: Arc<[u8]> = Arc::from(attestation.serialize().to_vec());
        self.retry_while_open(|| {
            let readings = Arc::clone(&readings);
            let scores = Arc::clone(&scores);
            let attestation = Arc::clone(&attestation);
            let clock = Arc::clone(&clock);
            async move {
                match self
                    .settle_event_once(event_id, readings, scores, attestation, clock)
                    .await
                {
                    Ok(()) => Ok(SettlementOutcome::Attested),
                    Err(SettleWriteError::Store(SettleStoreError::Unchanged)) => {
                        Ok(SettlementOutcome::Unchanged)
                    }
                    Err(SettleWriteError::Store(SettleStoreError::Expired)) => {
                        Ok(SettlementOutcome::Expired)
                    }
                    Err(SettleWriteError::Store(SettleStoreError::Sqlx(error))) => {
                        Err(WriteError::Database(error))
                    }
                    Err(SettleWriteError::Write(error)) => Err(error),
                }
            }
        })
        .await
    }

    #[sole_writer::write(conn)]
    async fn settle_event_once(
        &self,
        event_id: Uuid,
        readings: Arc<Vec<Reading>>,
        scores: Arc<Vec<EntryScore>>,
        attestation: Arc<[u8]>,
        clock: crate::oracle::Clock,
    ) -> Result<(), SettleWriteError> {
        self.events
            .settle_event(conn, event_id, &readings, &scores, &attestation, &clock)
            .await
    }

    /// Stores provisional scores, without changing signed events.
    pub async fn update_entry_scores(&self, scores: Vec<EntryScore>) -> Result<(), WriteError> {
        if scores.is_empty() {
            return Ok(());
        }
        let scores = Arc::new(scores);
        self.retry_while_open(|| self.update_entry_scores_once(Arc::clone(&scores)))
            .await
    }

    #[sole_writer::write(conn)]
    async fn update_entry_scores_once(
        &self,
        scores: Arc<Vec<EntryScore>>,
    ) -> Result<(), WriteError> {
        self.events.update_entry_scores(conn, &scores).await
    }

    /// Replaces an event's readings with the latest values, one row per
    /// `(target, metric)`, without changing signed events.
    pub async fn replace_readings(
        &self,
        event_id: Uuid,
        readings: Vec<Reading>,
    ) -> Result<(), WriteError> {
        let readings = Arc::new(readings);
        self.retry_while_open(|| self.replace_readings_once(event_id, Arc::clone(&readings)))
            .await
    }

    #[sole_writer::write(conn)]
    async fn replace_readings_once(
        &self,
        event_id: Uuid,
        readings: Arc<Vec<Reading>>,
    ) -> Result<(), WriteError> {
        self.events
            .replace_readings(conn, event_id, &readings)
            .await
    }

    /// Stored readings for each of `event_ids`.
    pub async fn readings(
        &self,
        event_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<Reading>>, sqlx::Error> {
        self.events.readings(self.db.readers(), event_ids).await
    }

    // --- Line history & fits ---

    /// Windows of `hours` starting at or after `since` that the line pass
    /// has read: pairs stored and when it read them, by window start.
    pub async fn line_windows(
        &self,
        source: &str,
        hours: i64,
        since: OffsetDateTime,
    ) -> Result<HashMap<OffsetDateTime, (i64, OffsetDateTime)>, sqlx::Error> {
        self.lines
            .line_windows(self.db.readers(), source, hours, since)
            .await
    }

    /// Stores one window's pairs, replacing any from an earlier read, and
    /// records the read.
    pub async fn store_line_window(
        &self,
        source: &str,
        hours: i64,
        start: OffsetDateTime,
        pairs: Vec<LinePair>,
        read_at: OffsetDateTime,
    ) -> Result<(), WriteError> {
        let source: Arc<str> = Arc::from(source);
        let pairs = Arc::new(pairs);
        self.retry_while_open(|| {
            self.store_line_window_once(
                Arc::clone(&source),
                hours,
                start,
                Arc::clone(&pairs),
                read_at,
            )
        })
        .await
    }

    #[sole_writer::write(conn)]
    async fn store_line_window_once(
        &self,
        source: Arc<str>,
        hours: i64,
        start: OffsetDateTime,
        pairs: Arc<Vec<LinePair>>,
        read_at: OffsetDateTime,
    ) -> Result<(), WriteError> {
        self.lines
            .store_line_window(conn, &source, hours, start, &pairs, read_at)
            .await
    }

    /// Pairs of one metric from `hours` windows starting at or after `since`.
    pub async fn line_pairs(
        &self,
        source: &str,
        hours: i64,
        metric: &str,
        since: OffsetDateTime,
    ) -> Result<Vec<LinePair>, sqlx::Error> {
        self.lines
            .line_pairs(self.db.readers(), source, hours, metric, since)
            .await
    }

    /// Pairs of `targets` and `metrics` from `hours` windows starting at or
    /// after `since`, each target and metric's oldest first.
    pub async fn target_line_pairs(
        &self,
        source: &str,
        hours: i64,
        targets: &[String],
        metrics: &[String],
        since: OffsetDateTime,
    ) -> Result<Vec<LinePair>, sqlx::Error> {
        self.lines
            .target_line_pairs(self.db.readers(), source, hours, targets, metrics, since)
            .await
    }

    /// When the stored fit for `hours` windows was made, if there is one.
    pub async fn line_fitted_at(
        &self,
        source: &str,
        hours: i64,
    ) -> Result<Option<OffsetDateTime>, sqlx::Error> {
        self.lines
            .line_fitted_at(self.db.readers(), source, hours)
            .await
    }

    /// Replaces every stored line for `hours` windows with `lines`.
    pub async fn replace_line_fits(
        &self,
        source: &str,
        hours: i64,
        lines: Vec<Line>,
    ) -> Result<(), WriteError> {
        let source: Arc<str> = Arc::from(source);
        let lines = Arc::new(lines);
        self.retry_while_open(|| {
            self.replace_line_fits_once(Arc::clone(&source), hours, Arc::clone(&lines))
        })
        .await
    }

    #[sole_writer::write(conn)]
    async fn replace_line_fits_once(
        &self,
        source: Arc<str>,
        hours: i64,
        lines: Arc<Vec<Line>>,
    ) -> Result<(), WriteError> {
        self.lines
            .replace_line_fits(conn, &source, hours, &lines)
            .await
    }

    /// Stored lines of `hours` windows for `targets` and `metrics`, with the
    /// pooled line (empty target) of each metric.
    pub async fn line_fits(
        &self,
        source: &str,
        hours: i64,
        targets: &[String],
        metrics: &[String],
    ) -> Result<Vec<Line>, sqlx::Error> {
        self.lines
            .line_fits(self.db.readers(), source, hours, targets, metrics)
            .await
    }

    /// Drops history of windows that started before `before`.
    pub async fn prune_line_history(
        &self,
        source: &str,
        hours: i64,
        before: OffsetDateTime,
    ) -> Result<(), WriteError> {
        let source: Arc<str> = Arc::from(source);
        self.retry_while_open(|| self.prune_line_history_once(Arc::clone(&source), hours, before))
            .await
    }

    #[sole_writer::write(conn)]
    async fn prune_line_history_once(
        &self,
        source: Arc<str>,
        hours: i64,
        before: OffsetDateTime,
    ) -> Result<(), WriteError> {
        self.lines
            .prune_line_history(conn, &source, hours, before)
            .await
    }

    // --- Nostr outbox ---

    /// Queues `stage` of `event_id` for each relay. Rows already queued or
    /// published are kept as they are.
    #[sole_writer::write(conn)]
    pub async fn queue_publication(
        &self,
        event_id: Uuid,
        stage: Stage,
        relays: Vec<String>,
        now: i64,
    ) -> Result<(), WriteError> {
        self.publications
            .queue_publication(conn, event_id, stage, &relays, now)
            .await
    }

    /// Queues every event whose signing date is at or after `since` for
    /// each relay: its announcement, and its attestation once signed.
    pub async fn queue_recent_publications(
        &self,
        since: i64,
        relays: Vec<String>,
        now: i64,
    ) -> Result<u64, WriteError> {
        let relays = Arc::new(relays);
        self.retry_while_open(|| {
            self.queue_recent_publications_once(since, Arc::clone(&relays), now)
        })
        .await
    }

    #[sole_writer::write(conn)]
    async fn queue_recent_publications_once(
        &self,
        since: i64,
        relays: Arc<Vec<String>>,
        now: i64,
    ) -> Result<u64, WriteError> {
        self.publications
            .queue_recent_publications(conn, since, &relays, now)
            .await
    }

    /// Unpublished rows for `relays` due at `now`, longest waiting first.
    pub async fn due_publications(
        &self,
        relays: &[String],
        now: i64,
        limit: usize,
    ) -> Result<Vec<DuePublication>, sqlx::Error> {
        self.publications
            .due_publications(self.db.readers(), relays, now, limit)
            .await
    }

    /// Rows for `relays` not yet published, due or waiting to retry.
    pub async fn publication_backlog(&self, relays: &[String]) -> Result<u64, sqlx::Error> {
        self.publications
            .publication_backlog(self.db.readers(), relays)
            .await
    }

    /// The newest `created_at` among Nostr events published for `event_id`.
    pub async fn latest_publication(&self, event_id: Uuid) -> Result<Option<i64>, sqlx::Error> {
        self.publications
            .latest_publication(self.db.readers(), event_id)
            .await
    }

    /// Marks `stages` of `event_id` published to `relay` as the Nostr
    /// event `nostr_event_id`.
    pub async fn publication_sent(
        &self,
        event_id: Uuid,
        relay: String,
        stages: Vec<Stage>,
        nostr_event_id: String,
        created_at: i64,
        now: i64,
    ) -> Result<(), WriteError> {
        let relay: Arc<str> = Arc::from(relay);
        let stages = Arc::new(stages);
        let nostr_event_id: Arc<str> = Arc::from(nostr_event_id);
        self.retry_while_open(|| {
            self.publication_sent_once(
                event_id,
                Arc::clone(&relay),
                Arc::clone(&stages),
                Arc::clone(&nostr_event_id),
                created_at,
                now,
            )
        })
        .await
    }

    #[sole_writer::write(conn)]
    async fn publication_sent_once(
        &self,
        event_id: Uuid,
        relay: Arc<str>,
        stages: Arc<Vec<Stage>>,
        nostr_event_id: Arc<str>,
        created_at: i64,
        now: i64,
    ) -> Result<(), WriteError> {
        self.publications
            .publication_sent(
                conn,
                publication::SentPublication {
                    event_id,
                    relay: &relay,
                    stages: &stages,
                    nostr_event_id: &nostr_event_id,
                    created_at,
                    now,
                },
            )
            .await
    }

    /// Records a failed attempt for `stages` of `event_id` on `relay` and
    /// schedules the next.
    pub async fn publication_failed(
        &self,
        event_id: Uuid,
        relay: String,
        stages: Vec<Stage>,
        error: String,
        now: i64,
    ) -> Result<(), WriteError> {
        let relay: Arc<str> = Arc::from(relay);
        let stages = Arc::new(stages);
        let error: Arc<str> = Arc::from(error);
        self.retry_while_open(|| {
            self.publication_failed_once(
                event_id,
                Arc::clone(&relay),
                Arc::clone(&stages),
                Arc::clone(&error),
                now,
            )
        })
        .await
    }

    #[sole_writer::write(conn)]
    async fn publication_failed_once(
        &self,
        event_id: Uuid,
        relay: Arc<str>,
        stages: Arc<Vec<Stage>>,
        error: Arc<str>,
        now: i64,
    ) -> Result<(), WriteError> {
        self.publications
            .publication_failed(conn, event_id, &relay, &stages, &error, now)
            .await
    }

    /// Drops the unpublished rows of an event that no longer exists.
    pub async fn drop_publications(&self, event_id: Uuid) -> Result<(), WriteError> {
        self.retry_while_open(|| self.drop_publications_once(event_id))
            .await
    }

    #[sole_writer::write(conn)]
    async fn drop_publications_once(&self, event_id: Uuid) -> Result<(), WriteError> {
        self.publications.drop_publications(conn, event_id).await
    }
}
