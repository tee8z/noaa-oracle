//! Pure SQL queries for events, entries, readings, settlement blocks, leases,
//! oracle metadata, and NIP-98 replay claims. No `sole-writer` imports live here:
//! reads run against `&SqlitePool` and writes run against `&mut SqliteConnection`
//! inside the sole writer's `BEGIN IMMEDIATE` transaction.

use std::collections::{HashMap, HashSet};

use dlctix::{
    EventLockingConditions,
    musig2::secp256k1::XOnlyPublicKey,
    secp::{MaybeScalar, Point},
};
use serde::de::DeserializeOwned;
use sqlx::{AssertSqlSafe, Row, SqliteConnection, SqlitePool, sqlite::SqliteRow};
use time::OffsetDateTime;
use uuid::Uuid;

use super::{AwaitingAttestation, EntryScore};
use crate::{
    events::{
        EXPIRY_AFTER_SIGNING, Entry, EventCounts, EventListQuery, EventRecord, EventStatus,
        NewEvent, SettlementBlock, StreakRoundPick, StreakRoundRecord, SubmitStreakPick,
        ValueOptions,
    },
    lines::{Line, LineLevel},
    scoring::{
        Pick, ScoringRules, StreakConfig, StreakEliminationReason, StreakPickMode,
        StreakPickOutcome, StreakPrediction, StreakStanding,
    },
    signing::EventNonce,
    sources::Reading,
};

const ORACLE_NAME: &str = "4casttruth";

/// Columns every [`EventRecord`] query selects; callers add `WHERE`,
/// `GROUP BY e.id`, and ordering.
const EVENT_SELECT: &str = "SELECT e.id, e.source, e.signing_date, e.start_observation_date,
        e.end_observation_date, e.locations, e.metrics, e.total_allowed_entries,
        e.number_of_places_win, e.number_of_values_per_entry, e.nonce_salt,
        e.nonce_point, e.coordinator_pubkey, e.attestation, e.unlisted, e.scoring_rules,
        e.settled_without_entries_at, e.streak_total_rounds, e.streak_round_interval_secs,
        e.streak_observation_window_secs, e.streak_strikes_allowed, e.streak_pick_mode,
        COUNT(ee.id) AS total_entries
     FROM events e
     LEFT JOIN events_entries ee ON ee.event_id = e.id";

/// Events on the public list: not created unlisted.
const LISTED: &str = "e.unlisted = 0";

/// Column values for a new event, encoded before the write is queued so the
/// writer only performs SQL.
pub(super) struct EventInsert {
    pub(super) id: String,
    pub(super) source: String,
    pub(super) total_allowed_entries: i64,
    pub(super) number_of_places_win: i64,
    pub(super) number_of_values_per_entry: i64,
    pub(super) signing_date: i64,
    pub(super) start_observation_date: i64,
    pub(super) end_observation_date: i64,
    pub(super) nonce_salt: Vec<u8>,
    pub(super) nonce_point: Vec<u8>,
    pub(super) event_announcement: Vec<u8>,
    pub(super) locations: String,
    pub(super) metrics: String,
    pub(super) coordinator_pubkey: String,
    pub(super) unlisted: bool,
    pub(super) scoring_rules: &'static str,
    pub(super) streak_total_rounds: Option<i64>,
    pub(super) streak_round_interval_secs: Option<i64>,
    pub(super) streak_observation_window_secs: Option<i64>,
    pub(super) streak_strikes_allowed: Option<i64>,
    pub(super) streak_pick_mode: Option<&'static str>,
}

impl EventInsert {
    pub(super) fn encode(event: &NewEvent) -> Result<Self, sqlx::Error> {
        let count = |value: usize| {
            i64::try_from(value).map_err(|error| sqlx::Error::Encode(Box::new(error)))
        };
        let json_vec = serde_json::to_vec(&event.event_announcement)
            .map_err(|error| sqlx::Error::Encode(Box::new(error)))?;
        let locations = serde_json::to_string(&event.locations)
            .map_err(|error| sqlx::Error::Encode(Box::new(error)))?;
        let metrics = serde_json::to_string(&event.metrics)
            .map_err(|error| sqlx::Error::Encode(Box::new(error)))?;
        let (
            streak_total_rounds,
            streak_round_interval_secs,
            streak_observation_window_secs,
            streak_strikes_allowed,
            streak_pick_mode,
        ) = match event.streak {
            Some(s) => (
                Some(i64::from(s.total_rounds)),
                Some(
                    i64::try_from(s.round_interval_secs)
                        .map_err(|error| sqlx::Error::Encode(Box::new(error)))?,
                ),
                Some(
                    i64::try_from(s.observation_window_secs)
                        .map_err(|error| sqlx::Error::Encode(Box::new(error)))?,
                ),
                Some(i64::from(s.strikes_allowed)),
                Some(s.pick_mode.as_str()),
            ),
            None => (None, None, None, None, None),
        };
        Ok(Self {
            id: event.id.to_string(),
            source: event.source.clone(),
            total_allowed_entries: count(event.total_allowed_entries)?,
            number_of_places_win: count(event.number_of_places_win)?,
            number_of_values_per_entry: count(event.number_of_values_per_entry)?,
            signing_date: event.signing_date.unix_timestamp(),
            start_observation_date: event.start_observation_date.unix_timestamp(),
            end_observation_date: event.end_observation_date.unix_timestamp(),
            nonce_salt: event.nonce.salt.to_vec(),
            nonce_point: event.nonce.point.serialize().to_vec(),
            event_announcement: json_vec,
            locations,
            metrics,
            coordinator_pubkey: event.coordinator_pubkey.clone(),
            unlisted: event.unlisted,
            scoring_rules: event.scoring_rules.as_str(),
            streak_total_rounds,
            streak_round_interval_secs,
            streak_observation_window_secs,
            streak_strikes_allowed,
            streak_pick_mode,
        })
    }
}

/// Internal error returned by [`EventStore::settle_event`] so returning
/// `Unchanged` or `Expired` causes the sole writer to roll back the enclosing
/// transaction rather than committing partial evidence.
#[derive(Debug)]
pub(super) enum SettleStoreError {
    Unchanged,
    Expired,
    Sqlx(sqlx::Error),
}

impl From<sqlx::Error> for SettleStoreError {
    fn from(error: sqlx::Error) -> Self {
        Self::Sqlx(error)
    }
}

#[derive(Clone, Default)]
pub(super) struct EventStore;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubmitEntriesOutcome {
    Added,
    AlreadySubmitted,
    EventNotFound,
    WrongCoordinator,
    Closed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubmitStreakPickOutcome {
    Saved(StreakRoundPick),
    EventNotFound,
    WrongCoordinator,
    NotStreakEvent,
    EventFinalized,
    EntriesNotSubmitted,
    InvalidRound,
    RoundNotOpen,
    RoundLocked,
    RoundSettled,
    EntryNotFound,
    EntryEliminated,
    UnknownLocation,
    UnscoredField,
}

impl EventStore {
    pub(super) async fn claim_auth_event(
        &self,
        conn: &mut SqliteConnection,
        id: &str,
        expires_at: i64,
        capacity: i64,
        now: OffsetDateTime,
    ) -> Result<bool, sqlx::Error> {
        let now_secs = now.unix_timestamp();
        sqlx::query("DELETE FROM nip98_consumed_events WHERE expires_at < ?")
            .bind(now_secs)
            .execute(&mut *conn)
            .await?;
        // The body read, write queue, or lock acquisition can outlive the
        // extractor's freshness check. Recheck after taking the write lock.
        if expires_at < now_secs {
            return Err(sqlx::Error::Protocol(
                "Authentication proof expired before storage".into(),
            ));
        }
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM nip98_consumed_events WHERE event_id = ?)",
        )
        .bind(id)
        .fetch_one(&mut *conn)
        .await?;
        if exists {
            return Ok(false);
        }
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM nip98_consumed_events")
            .fetch_one(&mut *conn)
            .await?;
        if count >= capacity {
            return Err(sqlx::Error::Protocol(
                "Authentication replay capacity reached".into(),
            ));
        }
        sqlx::query("INSERT INTO nip98_consumed_events (event_id, expires_at) VALUES (?, ?)")
            .bind(id)
            .bind(expires_at)
            .execute(&mut *conn)
            .await?;
        Ok(true)
    }

    pub(super) async fn add_oracle_metadata(
        &self,
        conn: &mut SqliteConnection,
        pubkey_bytes: &[u8],
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO oracle_metadata (pubkey, name) VALUES (?, ?)
             ON CONFLICT(pubkey) DO NOTHING",
        )
        .bind(pubkey_bytes)
        .bind(ORACLE_NAME)
        .execute(&mut *conn)
        .await?;
        Ok(())
    }

    pub(super) async fn get_stored_public_key(
        &self,
        pool: &SqlitePool,
    ) -> Result<Option<XOnlyPublicKey>, sqlx::Error> {
        let row: Option<(Vec<u8>,)> = sqlx::query_as("SELECT pubkey FROM oracle_metadata LIMIT 1")
            .fetch_optional(pool)
            .await?;
        row.map(|(bytes,)| {
            let bytes: [u8; 32] = bytes
                .as_slice()
                .try_into()
                .map_err(|error| decode_error("pubkey", error))?;
            XOnlyPublicKey::from_byte_array(bytes).map_err(|error| decode_error("pubkey", error))
        })
        .transpose()
    }

    pub(super) async fn add_event(
        &self,
        conn: &mut SqliteConnection,
        row: &EventInsert,
        lines: &[Line],
        rounds: &[StreakRoundRecord],
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO events (
                id, source, total_allowed_entries, number_of_places_win,
                number_of_values_per_entry, signing_date,
                start_observation_date, end_observation_date,
                nonce_salt, nonce_point, event_announcement,
                locations, metrics, coordinator_pubkey, unlisted, scoring_rules,
                streak_total_rounds, streak_round_interval_secs,
                streak_observation_window_secs, streak_strikes_allowed, streak_pick_mode
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&row.id)
        .bind(&row.source)
        .bind(row.total_allowed_entries)
        .bind(row.number_of_places_win)
        .bind(row.number_of_values_per_entry)
        .bind(row.signing_date)
        .bind(row.start_observation_date)
        .bind(row.end_observation_date)
        .bind(&row.nonce_salt)
        .bind(&row.nonce_point)
        .bind(&row.event_announcement)
        .bind(&row.locations)
        .bind(&row.metrics)
        .bind(&row.coordinator_pubkey)
        .bind(row.unlisted)
        .bind(row.scoring_rules)
        .bind(row.streak_total_rounds)
        .bind(row.streak_round_interval_secs)
        .bind(row.streak_observation_window_secs)
        .bind(row.streak_strikes_allowed)
        .bind(row.streak_pick_mode)
        .execute(&mut *conn)
        .await?;
        for line in lines {
            sqlx::query(
                "INSERT INTO event_lines (
                    event_id, target, metric, lower, upper, level, window_hours,
                    windows, over, par, under, first_window, last_window, fitted_at
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&row.id)
            .bind(&line.target)
            .bind(&line.metric)
            .bind(line.lower)
            .bind(line.upper)
            .bind(line.level.as_str())
            .bind(line.window_hours)
            .bind(line.windows)
            .bind(line.over)
            .bind(line.par)
            .bind(line.under)
            .bind(line.first_window.unix_timestamp())
            .bind(line.last_window.unix_timestamp())
            .bind(line.fitted_at.unix_timestamp())
            .execute(&mut *conn)
            .await?;
        }
        for round in rounds {
            sqlx::query(
                "INSERT INTO event_rounds (
                    event_id, round_number, open_at, start_observation_date, end_observation_date
                ) VALUES (?, ?, ?, ?, ?)",
            )
            .bind(&row.id)
            .bind(i64::from(round.round_number))
            .bind(round.open_at.unix_timestamp())
            .bind(round.start_observation_date.unix_timestamp())
            .bind(round.end_observation_date.unix_timestamp())
            .execute(&mut *conn)
            .await?;
        }
        if !rounds.is_empty() && !lines.is_empty() {
            // Freeze Round 1's lines immediately on event creation.
            self.store_round_lines_inner(conn, &row.id, 1, lines)
                .await?;
        }
        Ok(())
    }

    pub(super) async fn store_round_lines(
        &self,
        conn: &mut SqliteConnection,
        event_id: Uuid,
        round_number: u32,
        lines: &[Line],
    ) -> Result<(), sqlx::Error> {
        self.store_round_lines_inner(conn, &event_id.to_string(), round_number, lines)
            .await
    }

    async fn store_round_lines_inner(
        &self,
        conn: &mut SqliteConnection,
        event_id: &str,
        round_number: u32,
        lines: &[Line],
    ) -> Result<(), sqlx::Error> {
        for line in lines {
            sqlx::query(
                "INSERT OR IGNORE INTO round_lines (
                    event_id, round_number, target, metric, lower, upper, level, window_hours,
                    windows, over, par, under, first_window, last_window, fitted_at
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(event_id)
            .bind(i64::from(round_number))
            .bind(&line.target)
            .bind(&line.metric)
            .bind(line.lower)
            .bind(line.upper)
            .bind(line.level.as_str())
            .bind(line.window_hours)
            .bind(line.windows)
            .bind(line.over)
            .bind(line.par)
            .bind(line.under)
            .bind(line.first_window.unix_timestamp())
            .bind(line.last_window.unix_timestamp())
            .bind(line.fitted_at.unix_timestamp())
            .execute(&mut *conn)
            .await?;
        }
        Ok(())
    }

    pub(super) async fn event_lines(
        &self,
        pool: &SqlitePool,
        event_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<Line>>, sqlx::Error> {
        if event_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let ids = serde_json::to_string(&event_ids.iter().map(Uuid::to_string).collect::<Vec<_>>())
            .map_err(|error| sqlx::Error::Encode(Box::new(error)))?;
        let rows = sqlx::query(
            "SELECT event_id, target, metric, lower, upper, level, window_hours, windows,
                    over, par, under, first_window, last_window, fitted_at
             FROM event_lines WHERE event_id IN (SELECT value FROM json_each(?))
             ORDER BY event_id, target, metric",
        )
        .bind(ids)
        .fetch_all(pool)
        .await?;
        let mut lines: HashMap<Uuid, Vec<Line>> = HashMap::new();
        for row in &rows {
            lines
                .entry(uuid_column(row, "event_id")?)
                .or_default()
                .push(line_from_row(row)?);
        }
        Ok(lines)
    }

    pub(super) async fn submit_event_entries(
        &self,
        conn: &mut SqliteConnection,
        event_id: Uuid,
        coordinator_pubkey: &str,
        now: OffsetDateTime,
        entries: &[Entry],
        opening_picks: &[SubmitStreakPick],
    ) -> Result<SubmitEntriesOutcome, sqlx::Error> {
        let row = sqlx::query(
            "SELECT coordinator_pubkey, end_observation_date, total_allowed_entries,
                    attestation, settled_without_entries_at
             FROM events WHERE id = ?",
        )
        .bind(event_id.to_string())
        .fetch_optional(&mut *conn)
        .await?;
        let Some(row) = row else {
            return Ok(SubmitEntriesOutcome::EventNotFound);
        };
        let owner: String = row.try_get("coordinator_pubkey")?;
        if owner != coordinator_pubkey {
            return Ok(SubmitEntriesOutcome::WrongCoordinator);
        }
        let end_observation_date: i64 = row.try_get("end_observation_date")?;
        let total_allowed_entries: i64 = row.try_get("total_allowed_entries")?;
        let attestation: Option<Vec<u8>> = row.try_get("attestation")?;
        let settled_without_entries_at: Option<i64> = row.try_get("settled_without_entries_at")?;
        if attestation.is_some()
            || settled_without_entries_at.is_some()
            || now.unix_timestamp() >= end_observation_date
        {
            return Ok(SubmitEntriesOutcome::Closed);
        }
        if usize::try_from(total_allowed_entries).ok() != Some(entries.len()) {
            return Ok(SubmitEntriesOutcome::Closed);
        }
        // The opening band was frozen at event creation. Recheck the deadline
        // inside the writer, before inserting even one participant.
        if !opening_picks.is_empty() {
            let lock = sqlx::query_scalar::<_, i64>(
                "SELECT start_observation_date FROM event_rounds
                 WHERE event_id = ? AND round_number = 1 AND settled_at IS NULL",
            )
            .bind(event_id.to_string())
            .fetch_optional(&mut *conn)
            .await?;
            if lock.is_none_or(|at| now.unix_timestamp() >= at) {
                return Ok(SubmitEntriesOutcome::Closed);
            }
        }
        if !self.add_event_entries(conn, event_id, entries).await? {
            // Retrying a registration must never overwrite a later weekly edit.
            return Ok(SubmitEntriesOutcome::AlreadySubmitted);
        }
        for pick in opening_picks {
            sqlx::query(
                "INSERT INTO round_picks
                    (event_id, round_number, entry_id, target, metric, prediction, submitted_at, outcome, margin_tenths)
                 VALUES (?, 1, ?, ?, ?, ?, ?, 'pending', 0)",
            )
            .bind(event_id.to_string())
            .bind(pick.entry_id.to_string())
            .bind(&pick.target)
            .bind(&pick.metric)
            .bind(pick.prediction.as_str())
            .bind(now.unix_timestamp())
            .execute(&mut *conn)
            .await?;
        }
        Ok(SubmitEntriesOutcome::Added)
    }

    pub(super) async fn add_event_entries(
        &self,
        conn: &mut SqliteConnection,
        event_id: Uuid,
        entries: &[Entry],
    ) -> Result<bool, sqlx::Error> {
        let existing: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM events_entries WHERE event_id = ?")
                .bind(event_id.to_string())
                .fetch_one(&mut *conn)
                .await?;
        if existing > 0 {
            return Ok(false);
        }
        let is_streak =
            sqlx::query_scalar::<_, String>("SELECT scoring_rules FROM events WHERE id = ?")
                .bind(event_id.to_string())
                .fetch_optional(&mut *conn)
                .await?
                .is_some_and(|rules| rules == ScoringRules::Streak.as_str());
        for entry in entries {
            sqlx::query("INSERT INTO events_entries (id, event_id) VALUES (?, ?)")
                .bind(entry.id.to_string())
                .bind(event_id.to_string())
                .execute(&mut *conn)
                .await?;
            if is_streak {
                sqlx::query("INSERT INTO streak_standings (event_id, entry_id) VALUES (?, ?)")
                    .bind(event_id.to_string())
                    .bind(entry.id.to_string())
                    .execute(&mut *conn)
                    .await?;
            }
            for (position, pick) in entry.picks.iter().enumerate() {
                sqlx::query(
                    "INSERT INTO entry_picks (entry_id, position, target, metric, prediction, captain)
                     VALUES (?, ?, ?, ?, ?, ?)",
                )
                .bind(entry.id.to_string())
                .bind(i64::try_from(position).unwrap_or(i64::MAX))
                .bind(&pick.target)
                .bind(&pick.metric)
                .bind(pick.prediction.as_str())
                .bind(i64::from(pick.captain))
                .execute(&mut *conn)
                .await?;
            }
        }
        Ok(true)
    }

    pub(super) async fn get_event(
        &self,
        pool: &SqlitePool,
        id: Uuid,
    ) -> Result<Option<EventRecord>, sqlx::Error> {
        // Only constant SQL is interpolated; the id is bound.
        let sql = format!("{EVENT_SELECT} WHERE e.id = ? GROUP BY e.id");
        let row = sqlx::query(AssertSqlSafe(sql))
            .bind(id.to_string())
            .fetch_optional(pool)
            .await?;
        row.as_ref().map(event_from_row).transpose()
    }

    pub(super) async fn list_events(
        &self,
        pool: &SqlitePool,
        ids: &[Uuid],
        limit: usize,
    ) -> Result<Vec<EventRecord>, sqlx::Error> {
        let filter = if ids.is_empty() {
            String::new()
        } else {
            format!(" WHERE e.id IN ({})", vec!["?"; ids.len()].join(","))
        };
        // Only `?` placeholders are interpolated; ids and the limit are bound.
        let sql = format!("{EVENT_SELECT}{filter} GROUP BY e.id ORDER BY e.id DESC LIMIT ?");
        let mut query = sqlx::query(AssertSqlSafe(sql));
        for id in ids {
            query = query.bind(id.to_string());
        }
        let rows = query
            .bind(i64::try_from(limit).unwrap_or(i64::MAX))
            .fetch_all(pool)
            .await?;
        rows.iter().map(event_from_row).collect()
    }

    pub(super) async fn event_page(
        &self,
        pool: &SqlitePool,
        query: &EventListQuery,
        now: OffsetDateTime,
    ) -> Result<Vec<EventRecord>, sqlx::Error> {
        let now = now.unix_timestamp();
        let mut conditions = vec![];
        let mut binds = vec![];
        if !query.include_unlisted {
            conditions.push(LISTED);
        }
        if let Some(status) = query.status {
            let (condition, now_binds) = status_condition(status);
            conditions.push(condition);
            binds.extend(std::iter::repeat_n(now, now_binds));
        }
        let before = query.before.map(|id| id.to_string());
        if before.is_some() {
            conditions.push("e.id < ?");
        }
        let filter = if conditions.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", conditions.join(" AND "))
        };
        // Only constant conditions are interpolated; values are bound.
        let sql = format!("{EVENT_SELECT}{filter} GROUP BY e.id ORDER BY e.id DESC LIMIT ?");
        let mut statement = sqlx::query(AssertSqlSafe(sql));
        for value in binds {
            statement = statement.bind(value);
        }
        if let Some(before) = before {
            statement = statement.bind(before);
        }
        let rows = statement
            .bind(i64::try_from(query.limit).unwrap_or(i64::MAX))
            .fetch_all(pool)
            .await?;
        rows.iter().map(event_from_row).collect()
    }

    pub(super) async fn event_counts(
        &self,
        pool: &SqlitePool,
        include_unlisted: bool,
        now: OffsetDateTime,
    ) -> Result<EventCounts, sqlx::Error> {
        let now = now.unix_timestamp();
        let row = sqlx::query(
            "WITH e AS (
                 SELECT attestation, start_observation_date AS start_,
                        end_observation_date AS end_, (? OR unlisted = 0) AS counted, unlisted,
                        EXISTS (SELECT 1 FROM events_entries x WHERE x.event_id = events.id)
                            AS has_entries
                 FROM events)
             SELECT
                 COALESCE(SUM(counted AND attestation IS NULL AND ? < start_), 0) AS live,
                 COALESCE(SUM(counted AND attestation IS NULL AND start_ <= ? AND ? < end_), 0)
                     AS running,
                 COALESCE(SUM(counted AND attestation IS NULL AND end_ <= ? AND has_entries), 0)
                     AS completed,
                 COALESCE(SUM(counted AND attestation IS NULL AND end_ <= ? AND NOT has_entries), 0)
                     AS without_entries,
                 COALESCE(SUM(counted AND attestation IS NOT NULL), 0) AS signed,
                 COALESCE(SUM(unlisted), 0) AS unlisted
             FROM e",
        )
        .bind(include_unlisted)
        .bind(now)
        .bind(now)
        .bind(now)
        .bind(now)
        .bind(now)
        .fetch_one(pool)
        .await?;
        Ok(EventCounts {
            live: count_column(&row, "live")?,
            running: count_column(&row, "running")?,
            completed: count_column(&row, "completed")?,
            without_entries: count_column(&row, "without_entries")?,
            signed: count_column(&row, "signed")?,
            unlisted: count_column(&row, "unlisted")?,
        })
    }

    pub(super) async fn awaiting_attestation(
        &self,
        pool: &SqlitePool,
        now: OffsetDateTime,
    ) -> Result<AwaitingAttestation, sqlx::Error> {
        let row = sqlx::query(
            "SELECT COALESCE(SUM(e.signing_date + ?1 > ?2), 0) AS awaiting,
                COALESCE(SUM(e.signing_date + ?1 <= ?2), 0) AS expired,
                MIN(CASE WHEN e.signing_date + ?1 > ?2 THEN e.signing_date END) AS oldest_signing_date,
                COALESCE(SUM(e.signing_date + ?1 > ?2
                    AND (b.source_coverage IS 1 OR b.code IS 'baseline_unavailable')), 0)
                    AS blocked_on_source_coverage,
                COALESCE(SUM(e.signing_date + ?1 > ?2 AND b.code IS 'baseline_unavailable'), 0)
                    AS unsettleable,
                MIN(CASE WHEN e.signing_date + ?1 > ?2
                    AND b.source_coverage IS NOT 1
                    AND b.code IS NOT 'baseline_unavailable'
                    THEN e.signing_date END) AS oldest_attestable_signing_date
             FROM events e LEFT JOIN event_settlement_blocks b ON b.event_id = e.id
             WHERE e.attestation IS NULL AND e.end_observation_date <= ?2
               AND EXISTS (SELECT 1 FROM events_entries x WHERE x.event_id = e.id)",
        )
        .bind(EXPIRY_AFTER_SIGNING.whole_seconds())
        .bind(now.unix_timestamp())
        .fetch_one(pool)
        .await?;
        let date = |column: &str| -> Result<Option<OffsetDateTime>, sqlx::Error> {
            let seconds: Option<i64> = row.try_get(column)?;
            seconds
                .map(OffsetDateTime::from_unix_timestamp)
                .transpose()
                .map_err(|error| decode_error(column, error))
        };
        Ok(AwaitingAttestation {
            count: count_column(&row, "awaiting")?,
            expired: count_column(&row, "expired")?,
            oldest_signing_date: date("oldest_signing_date")?,
            blocked_on_source_coverage: count_column(&row, "blocked_on_source_coverage")?,
            unsettleable: count_column(&row, "unsettleable")?,
            oldest_attestable_signing_date: date("oldest_attestable_signing_date")?,
        })
    }

    pub(super) async fn events_to_settle(
        &self,
        pool: &SqlitePool,
        now: OffsetDateTime,
    ) -> Result<Vec<EventRecord>, sqlx::Error> {
        // Only constant SQL is interpolated.
        let sql = format!(
            "{EVENT_SELECT} WHERE e.attestation IS NULL AND e.settled_without_entries_at IS NULL
             AND e.signing_date + ? > ?
             GROUP BY e.id ORDER BY e.id"
        );
        let rows = sqlx::query(AssertSqlSafe(sql))
            .bind(EXPIRY_AFTER_SIGNING.whole_seconds())
            .bind(now.unix_timestamp())
            .fetch_all(pool)
            .await?;
        rows.iter().map(event_from_row).collect()
    }

    pub(super) async fn event_announcement(
        &self,
        pool: &SqlitePool,
        id: Uuid,
    ) -> Result<Option<EventLockingConditions>, sqlx::Error> {
        let row = sqlx::query("SELECT event_announcement FROM events WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(pool)
            .await?;
        row.as_ref()
            .map(|row| json_column(row, "event_announcement"))
            .transpose()
    }

    pub(super) async fn entries(
        &self,
        pool: &SqlitePool,
        event_id: Uuid,
        entry_id: Option<Uuid>,
    ) -> Result<Vec<Entry>, sqlx::Error> {
        let entry_filter = entry_id.map(|id| id.to_string());
        let rows = sqlx::query(
            "SELECT id, score, base_score FROM events_entries
             WHERE event_id = ? AND (? IS NULL OR id = ?)
             ORDER BY id",
        )
        .bind(event_id.to_string())
        .bind(&entry_filter)
        .bind(&entry_filter)
        .fetch_all(pool)
        .await?;
        let pick_rows = sqlx::query(
            "SELECT p.entry_id, p.target, p.metric, p.prediction, p.captain
             FROM entry_picks p
             JOIN events_entries ee ON ee.id = p.entry_id
             WHERE ee.event_id = ? AND (? IS NULL OR ee.id = ?)
             ORDER BY p.entry_id, p.position",
        )
        .bind(event_id.to_string())
        .bind(&entry_filter)
        .bind(&entry_filter)
        .fetch_all(pool)
        .await?;
        let mut picks: HashMap<Uuid, Vec<Pick>> = HashMap::new();
        for row in &pick_rows {
            let prediction: String = row.try_get("prediction")?;
            let captain: i64 = row.try_get("captain")?;
            picks
                .entry(uuid_column(row, "entry_id")?)
                .or_default()
                .push(Pick {
                    target: row.try_get("target")?,
                    metric: row.try_get("metric")?,
                    prediction: ValueOptions::from_storage(&prediction).ok_or_else(|| {
                        decode_error("prediction", format!("unknown prediction {prediction:?}"))
                    })?,
                    captain: captain != 0,
                });
        }
        rows.iter()
            .map(|row| {
                let id = uuid_column(row, "id")?;
                Ok(Entry {
                    id,
                    event_id,
                    picks: picks.remove(&id).unwrap_or_default(),
                    score: row.try_get("score")?,
                    base_score: row.try_get("base_score")?,
                })
            })
            .collect()
    }

    pub(super) async fn settlement_blocks(
        &self,
        pool: &SqlitePool,
        event_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, SettlementBlock>, sqlx::Error> {
        if event_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let ids = serde_json::to_string(&event_ids.iter().map(Uuid::to_string).collect::<Vec<_>>())
            .map_err(|error| sqlx::Error::Encode(Box::new(error)))?;
        let rows = sqlx::query(
            "SELECT b.event_id, b.code, b.message, b.checked_at
             FROM event_settlement_blocks b JOIN events e ON e.id = b.event_id
             WHERE e.attestation IS NULL AND b.event_id IN (SELECT value FROM json_each(?))",
        )
        .bind(ids)
        .fetch_all(pool)
        .await?;
        rows.iter()
            .map(|row| {
                let ts: i64 = row.try_get("checked_at")?;
                let checked_at = OffsetDateTime::from_unix_timestamp(ts)
                    .map_err(|error| decode_error("checked_at", error.to_string()))?;
                Ok((
                    uuid_column(row, "event_id")?,
                    SettlementBlock {
                        code: row.try_get("code")?,
                        message: row.try_get("message")?,
                        checked_at,
                    },
                ))
            })
            .collect()
    }

    pub(super) async fn set_settlement_block(
        &self,
        conn: &mut SqliteConnection,
        event_id: Uuid,
        block: &SettlementBlock,
        source_coverage: bool,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO event_settlement_blocks
                (event_id, code, message, checked_at, source_coverage)
             SELECT id, ?, ?, ?, ? FROM events
             WHERE id = ? AND attestation IS NULL AND settled_without_entries_at IS NULL
             ON CONFLICT(event_id) DO UPDATE SET code = excluded.code,
                message = excluded.message, checked_at = excluded.checked_at,
                source_coverage = excluded.source_coverage",
        )
        .bind(&block.code)
        .bind(&block.message)
        .bind(block.checked_at.unix_timestamp())
        .bind(source_coverage)
        .bind(event_id.to_string())
        .execute(&mut *conn)
        .await?;
        Ok(())
    }

    pub(super) async fn settle_without_entries(
        &self,
        conn: &mut SqliteConnection,
        event_id: Uuid,
        at: OffsetDateTime,
    ) -> Result<bool, sqlx::Error> {
        let event_id = event_id.to_string();
        let result = sqlx::query(
            "UPDATE events SET settled_without_entries_at = ?, updated_at = unixepoch()
             WHERE id = ? AND attestation IS NULL AND settled_without_entries_at IS NULL
               AND NOT EXISTS (SELECT 1 FROM events_entries x WHERE x.event_id = events.id)",
        )
        .bind(at.unix_timestamp())
        .bind(&event_id)
        .execute(&mut *conn)
        .await?;
        if result.rows_affected() == 0 {
            return Ok(false);
        }
        sqlx::query("DELETE FROM event_settlement_blocks WHERE event_id = ?")
            .bind(&event_id)
            .execute(&mut *conn)
            .await?;
        Ok(true)
    }

    pub(super) async fn take_lease(
        &self,
        conn: &mut SqliteConnection,
        name: &str,
        holder: &str,
        now_ms: i64,
        expires_at_ms: i64,
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query(
            "INSERT INTO leases (name, holder, expires_at) VALUES (?1, ?2, ?3)
             ON CONFLICT (name) DO UPDATE SET holder = excluded.holder, expires_at = excluded.expires_at
             WHERE leases.holder = excluded.holder OR leases.expires_at <= ?4",
        )
        .bind(name)
        .bind(holder)
        .bind(expires_at_ms)
        .bind(now_ms)
        .execute(&mut *conn)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub(super) async fn release_lease(
        &self,
        conn: &mut SqliteConnection,
        name: &str,
        holder: &str,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE leases SET expires_at = 0 WHERE name = ? AND holder = ?")
            .bind(name)
            .bind(holder)
            .execute(&mut *conn)
            .await?;
        Ok(())
    }

    #[cfg(test)]
    pub(super) async fn record_attestation(
        &self,
        conn: &mut SqliteConnection,
        event_id: Uuid,
        attestation: &[u8],
    ) -> Result<bool, sqlx::Error> {
        let result = sqlx::query(
            "UPDATE events SET attestation = ?, updated_at = unixepoch()
             WHERE id = ? AND attestation IS NULL",
        )
        .bind(attestation)
        .bind(event_id.to_string())
        .execute(&mut *conn)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub(super) async fn settle_event(
        &self,
        conn: &mut SqliteConnection,
        event_id: Uuid,
        readings: &[Reading],
        scores: &[EntryScore],
        attestation: &[u8],
        clock: &crate::oracle::Clock,
    ) -> Result<(), SettleStoreError> {
        let event_id = event_id.to_string();
        let Some(event) = sqlx::query(
            "SELECT signing_date, attestation IS NOT NULL AS attested FROM events WHERE id = ?",
        )
        .bind(&event_id)
        .fetch_optional(&mut *conn)
        .await?
        else {
            return Err(SettleStoreError::Unchanged);
        };
        if event.try_get::<bool, _>("attested")? {
            return Err(SettleStoreError::Unchanged);
        }
        let expires_at = event
            .try_get::<i64, _>("signing_date")?
            .saturating_add(EXPIRY_AFTER_SIGNING.whole_seconds());
        if clock().unix_timestamp() >= expires_at {
            return Err(SettleStoreError::Expired);
        }
        let result = sqlx::query(
            "UPDATE events SET attestation = ?, updated_at = unixepoch()
             WHERE id = ? AND attestation IS NULL",
        )
        .bind(attestation)
        .bind(&event_id)
        .execute(&mut *conn)
        .await?;
        if result.rows_affected() == 0 {
            return Err(SettleStoreError::Unchanged);
        }
        let entry_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM events_entries WHERE event_id = ?")
                .bind(&event_id)
                .fetch_one(&mut *conn)
                .await?;
        let distinct_ids: HashSet<_> = scores.iter().map(|score| score.id).collect();
        if scores.is_empty()
            || entry_count != scores.len() as i64
            || distinct_ids.len() != scores.len()
        {
            return Err(SettleStoreError::Sqlx(sqlx::Error::Protocol(
                "settlement scores must cover every event entry exactly once".into(),
            )));
        }
        for score in scores {
            let result = sqlx::query(
                "UPDATE events_entries
                 SET score = ?, base_score = ?, updated_at = unixepoch()
                 WHERE event_id = ? AND id = ?",
            )
            .bind(score.total_score)
            .bind(score.base_score)
            .bind(&event_id)
            .bind(score.id.to_string())
            .execute(&mut *conn)
            .await?;
            if result.rows_affected() != 1 {
                return Err(SettleStoreError::Sqlx(sqlx::Error::Protocol(
                    "settlement score does not belong to this event".into(),
                )));
            }
        }
        sqlx::query("DELETE FROM event_readings WHERE event_id = ?")
            .bind(&event_id)
            .execute(&mut *conn)
            .await?;
        for reading in readings {
            sqlx::query(
                "INSERT INTO event_readings (event_id, target, metric, baseline, observed)
                 VALUES (?, ?, ?, ?, ?)",
            )
            .bind(&event_id)
            .bind(&reading.target)
            .bind(&reading.metric)
            .bind(reading.baseline)
            .bind(reading.observed)
            .execute(&mut *conn)
            .await?;
        }
        sqlx::query("DELETE FROM event_settlement_blocks WHERE event_id = ?")
            .bind(&event_id)
            .execute(&mut *conn)
            .await?;
        // Score and reading writes can themselves cross the deadline.
        // Returning `Err` makes the sole writer roll back all evidence
        // instead of publishing a late signature.
        if clock().unix_timestamp() >= expires_at {
            return Err(SettleStoreError::Expired);
        }
        Ok(())
    }

    pub(super) async fn update_entry_scores(
        &self,
        conn: &mut SqliteConnection,
        scores: &[EntryScore],
    ) -> Result<(), sqlx::Error> {
        for score in scores {
            sqlx::query(
                "UPDATE events_entries
                 SET score = ?, base_score = ?, updated_at = unixepoch()
                 WHERE id = ? AND EXISTS (
                     SELECT 1 FROM events
                     WHERE events.id = events_entries.event_id
                       AND events.attestation IS NULL
                 )",
            )
            .bind(score.total_score)
            .bind(score.base_score)
            .bind(score.id.to_string())
            .execute(&mut *conn)
            .await?;
        }
        Ok(())
    }

    pub(super) async fn replace_readings(
        &self,
        conn: &mut SqliteConnection,
        event_id: Uuid,
        readings: &[Reading],
    ) -> Result<(), sqlx::Error> {
        let unsigned: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM events WHERE id = ? AND attestation IS NULL)",
        )
        .bind(event_id.to_string())
        .fetch_one(&mut *conn)
        .await?;
        if !unsigned {
            return Ok(());
        }
        sqlx::query("DELETE FROM event_readings WHERE event_id = ?")
            .bind(event_id.to_string())
            .execute(&mut *conn)
            .await?;
        for reading in readings {
            sqlx::query(
                "INSERT INTO event_readings (event_id, target, metric, baseline, observed)
                 VALUES (?, ?, ?, ?, ?)",
            )
            .bind(event_id.to_string())
            .bind(&reading.target)
            .bind(&reading.metric)
            .bind(reading.baseline)
            .bind(reading.observed)
            .execute(&mut *conn)
            .await?;
        }
        Ok(())
    }

    pub(super) async fn readings(
        &self,
        pool: &SqlitePool,
        event_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, Vec<Reading>>, sqlx::Error> {
        if event_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let placeholders = vec!["?"; event_ids.len()].join(",");
        // Only `?` placeholders are interpolated; ids are bound below.
        let sql = format!(
            "SELECT event_id, target, metric, baseline, observed FROM event_readings
             WHERE event_id IN ({placeholders}) ORDER BY event_id, target, metric"
        );
        let mut query = sqlx::query(AssertSqlSafe(sql));
        for id in event_ids {
            query = query.bind(id.to_string());
        }
        let mut readings: HashMap<Uuid, Vec<Reading>> = HashMap::new();
        for row in query.fetch_all(pool).await? {
            readings
                .entry(uuid_column(&row, "event_id")?)
                .or_default()
                .push(Reading {
                    target: row.try_get("target")?,
                    metric: row.try_get("metric")?,
                    baseline: row.try_get("baseline")?,
                    observed: row.try_get("observed")?,
                });
        }
        Ok(readings)
    }

    pub(super) async fn submit_streak_pick(
        &self,
        conn: &mut SqliteConnection,
        event_id: Uuid,
        round_number: u32,
        coordinator_pubkey: &str,
        pick: &SubmitStreakPick,
        now: OffsetDateTime,
    ) -> Result<SubmitStreakPickOutcome, sqlx::Error> {
        let event_row = sqlx::query(
            "SELECT coordinator_pubkey, scoring_rules, locations, metrics, attestation,
                    settled_without_entries_at
             FROM events WHERE id = ?",
        )
        .bind(event_id.to_string())
        .fetch_optional(&mut *conn)
        .await?;
        let Some(event_row) = event_row else {
            return Ok(SubmitStreakPickOutcome::EventNotFound);
        };
        let owner: String = event_row.try_get("coordinator_pubkey")?;
        if owner != coordinator_pubkey {
            return Ok(SubmitStreakPickOutcome::WrongCoordinator);
        }
        let scoring_rules: String = event_row.try_get("scoring_rules")?;
        if scoring_rules != ScoringRules::Streak.as_str() {
            return Ok(SubmitStreakPickOutcome::NotStreakEvent);
        }
        let attestation: Option<Vec<u8>> = event_row.try_get("attestation")?;
        let settled_without: Option<i64> = event_row.try_get("settled_without_entries_at")?;
        if attestation.is_some() || settled_without.is_some() {
            return Ok(SubmitStreakPickOutcome::EventFinalized);
        }
        let locations: Vec<String> = json_column(&event_row, "locations")?;
        if !locations.contains(&pick.target) {
            return Ok(SubmitStreakPickOutcome::UnknownLocation);
        }
        let metrics: Vec<String> = json_column(&event_row, "metrics")?;
        if !metrics.contains(&pick.metric) {
            return Ok(SubmitStreakPickOutcome::UnscoredField);
        }
        let entry_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM events_entries WHERE event_id = ?")
                .bind(event_id.to_string())
                .fetch_one(&mut *conn)
                .await?;
        if entry_count == 0 {
            return Ok(SubmitStreakPickOutcome::EntriesNotSubmitted);
        }
        let round_row = sqlx::query(
            "SELECT open_at, start_observation_date, settled_at
             FROM event_rounds WHERE event_id = ? AND round_number = ?",
        )
        .bind(event_id.to_string())
        .bind(i64::from(round_number))
        .fetch_optional(&mut *conn)
        .await?;
        let Some(round_row) = round_row else {
            return Ok(SubmitStreakPickOutcome::InvalidRound);
        };
        let open_at: i64 = round_row.try_get("open_at")?;
        let start_obs: i64 = round_row.try_get("start_observation_date")?;
        let settled_at: Option<i64> = round_row.try_get("settled_at")?;
        if settled_at.is_some() {
            return Ok(SubmitStreakPickOutcome::RoundSettled);
        }
        let now_ts = now.unix_timestamp();
        if now_ts < open_at {
            return Ok(SubmitStreakPickOutcome::RoundNotOpen);
        }
        if now_ts >= start_obs {
            return Ok(SubmitStreakPickOutcome::RoundLocked);
        }
        // Prior round must be settled before accepting picks for round > 1 so elimination
        // status is authoritative.
        if round_number > 1 {
            let prev_settled: Option<Option<i64>> = sqlx::query_scalar(
                "SELECT settled_at FROM event_rounds WHERE event_id = ? AND round_number = ?",
            )
            .bind(event_id.to_string())
            .bind(i64::from(round_number - 1))
            .fetch_optional(&mut *conn)
            .await?;
            if !matches!(prev_settled, Some(Some(_))) {
                return Ok(SubmitStreakPickOutcome::RoundNotOpen);
            }
        }
        let alive: Option<i64> = sqlx::query_scalar(
            "SELECT alive FROM streak_standings WHERE event_id = ? AND entry_id = ?",
        )
        .bind(event_id.to_string())
        .bind(pick.entry_id.to_string())
        .fetch_optional(&mut *conn)
        .await?;
        match alive {
            None => return Ok(SubmitStreakPickOutcome::EntryNotFound),
            Some(0) => return Ok(SubmitStreakPickOutcome::EntryEliminated),
            Some(_) => {}
        }
        sqlx::query(
            "INSERT INTO round_picks (
                event_id, round_number, entry_id, target, metric, prediction,
                submitted_at, outcome, margin_tenths
             ) VALUES (?, ?, ?, ?, ?, ?, ?, 'pending', 0)
             ON CONFLICT (event_id, round_number, entry_id) DO UPDATE SET
                target = excluded.target,
                metric = excluded.metric,
                prediction = excluded.prediction,
                submitted_at = excluded.submitted_at,
                outcome = 'pending',
                margin_tenths = 0",
        )
        .bind(event_id.to_string())
        .bind(i64::from(round_number))
        .bind(pick.entry_id.to_string())
        .bind(&pick.target)
        .bind(&pick.metric)
        .bind(pick.prediction.as_str())
        .bind(now_ts)
        .execute(&mut *conn)
        .await?;
        let submitted_at = timestamp(now_ts, "submitted_at")?;
        Ok(SubmitStreakPickOutcome::Saved(StreakRoundPick {
            round_number,
            entry_id: pick.entry_id,
            target: pick.target.clone(),
            metric: pick.metric.clone(),
            prediction: pick.prediction,
            submitted_at,
            outcome: StreakPickOutcome::Pending,
            margin_tenths: 0,
        }))
    }

    pub(super) async fn event_rounds(
        &self,
        pool: &SqlitePool,
        event_id: Uuid,
    ) -> Result<Vec<StreakRoundRecord>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT event_id, round_number, open_at, start_observation_date,
                    end_observation_date, settled_at
             FROM event_rounds
             WHERE event_id = ?
             ORDER BY round_number ASC",
        )
        .bind(event_id.to_string())
        .fetch_all(pool)
        .await?;
        rows.iter()
            .map(|row| {
                let round_number: i64 = row.try_get("round_number")?;
                let settled_at: Option<i64> = row.try_get("settled_at")?;
                Ok(StreakRoundRecord {
                    event_id: uuid_column(row, "event_id")?,
                    round_number: u32::try_from(round_number)
                        .map_err(|e| decode_error("round_number", e))?,
                    open_at: timestamp(row.try_get("open_at")?, "open_at")?,
                    start_observation_date: timestamp(
                        row.try_get("start_observation_date")?,
                        "start_observation_date",
                    )?,
                    end_observation_date: timestamp(
                        row.try_get("end_observation_date")?,
                        "end_observation_date",
                    )?,
                    settled_at: settled_at
                        .map(|ts| timestamp(ts, "settled_at"))
                        .transpose()?,
                })
            })
            .collect()
    }

    pub(super) async fn round_lines(
        &self,
        pool: &SqlitePool,
        event_id: Uuid,
    ) -> Result<HashMap<u32, Vec<Line>>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT round_number, target, metric, lower, upper, level, window_hours,
                    windows, over, par, under, first_window, last_window, fitted_at
             FROM round_lines
             WHERE event_id = ?
             ORDER BY round_number ASC, target ASC, metric ASC",
        )
        .bind(event_id.to_string())
        .fetch_all(pool)
        .await?;
        let mut map: HashMap<u32, Vec<Line>> = HashMap::new();
        for row in &rows {
            let round_number: i64 = row.try_get("round_number")?;
            let round_number =
                u32::try_from(round_number).map_err(|e| decode_error("round_number", e))?;
            map.entry(round_number)
                .or_default()
                .push(line_from_row(row)?);
        }
        Ok(map)
    }

    pub(super) async fn round_picks(
        &self,
        pool: &SqlitePool,
        event_id: Uuid,
    ) -> Result<HashMap<u32, Vec<StreakRoundPick>>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT round_number, entry_id, target, metric, prediction,
                    submitted_at, outcome, margin_tenths
             FROM round_picks
             WHERE event_id = ?
             ORDER BY round_number ASC, entry_id ASC",
        )
        .bind(event_id.to_string())
        .fetch_all(pool)
        .await?;
        let mut map: HashMap<u32, Vec<StreakRoundPick>> = HashMap::new();
        for row in &rows {
            let round_number: i64 = row.try_get("round_number")?;
            let round_number =
                u32::try_from(round_number).map_err(|e| decode_error("round_number", e))?;
            let prediction: String = row.try_get("prediction")?;
            let outcome: String = row.try_get("outcome")?;
            let margin_tenths: i64 = row.try_get("margin_tenths")?;
            map.entry(round_number).or_default().push(StreakRoundPick {
                round_number,
                entry_id: uuid_column(row, "entry_id")?,
                target: row.try_get("target")?,
                metric: row.try_get("metric")?,
                prediction: StreakPrediction::from_storage(&prediction).ok_or_else(|| {
                    decode_error("prediction", format!("unknown prediction {prediction:?}"))
                })?,
                submitted_at: timestamp(row.try_get("submitted_at")?, "submitted_at")?,
                outcome: StreakPickOutcome::from_storage(&outcome).ok_or_else(|| {
                    decode_error("outcome", format!("unknown outcome {outcome:?}"))
                })?,
                margin_tenths: u64::try_from(margin_tenths)
                    .map_err(|e| decode_error("margin_tenths", e))?,
            });
        }
        Ok(map)
    }

    pub(super) async fn round_readings(
        &self,
        pool: &SqlitePool,
        event_id: Uuid,
    ) -> Result<HashMap<u32, Vec<Reading>>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT round_number, target, metric, baseline, observed
             FROM round_readings
             WHERE event_id = ?
             ORDER BY round_number ASC, target ASC, metric ASC",
        )
        .bind(event_id.to_string())
        .fetch_all(pool)
        .await?;
        let mut map: HashMap<u32, Vec<Reading>> = HashMap::new();
        for row in &rows {
            let round_number: i64 = row.try_get("round_number")?;
            let round_number =
                u32::try_from(round_number).map_err(|e| decode_error("round_number", e))?;
            map.entry(round_number).or_default().push(Reading {
                target: row.try_get("target")?,
                metric: row.try_get("metric")?,
                baseline: row.try_get("baseline")?,
                observed: row.try_get("observed")?,
            });
        }
        Ok(map)
    }

    pub(super) async fn streak_standings(
        &self,
        pool: &SqlitePool,
        event_id: Uuid,
    ) -> Result<Vec<StreakStanding>, sqlx::Error> {
        let rows = sqlx::query(
            "SELECT entry_id, alive, strikes, current_streak, current_margin,
                    best_streak, best_margin, eliminated_round, elimination_reason
             FROM streak_standings
             WHERE event_id = ?
             ORDER BY entry_id ASC",
        )
        .bind(event_id.to_string())
        .fetch_all(pool)
        .await?;
        rows.iter()
            .map(|row| {
                let alive: i64 = row.try_get("alive")?;
                let strikes: i64 = row.try_get("strikes")?;
                let current_streak: i64 = row.try_get("current_streak")?;
                let current_margin: i64 = row.try_get("current_margin")?;
                let best_streak: i64 = row.try_get("best_streak")?;
                let best_margin: i64 = row.try_get("best_margin")?;
                let eliminated_round: Option<i64> = row.try_get("eliminated_round")?;
                let reason: Option<String> = row.try_get("elimination_reason")?;
                Ok(StreakStanding {
                    entry_id: uuid_column(row, "entry_id")?,
                    alive: alive != 0,
                    strikes: u32::try_from(strikes).map_err(|e| decode_error("strikes", e))?,
                    current_streak: u32::try_from(current_streak)
                        .map_err(|e| decode_error("current_streak", e))?,
                    current_margin: u64::try_from(current_margin)
                        .map_err(|e| decode_error("current_margin", e))?,
                    best_streak: u32::try_from(best_streak)
                        .map_err(|e| decode_error("best_streak", e))?,
                    best_margin: u64::try_from(best_margin)
                        .map_err(|e| decode_error("best_margin", e))?,
                    eliminated_round: eliminated_round
                        .map(|r| u32::try_from(r).map_err(|e| decode_error("eliminated_round", e)))
                        .transpose()?,
                    elimination_reason: reason
                        .map(|r| {
                            StreakEliminationReason::from_storage(&r).ok_or_else(|| {
                                decode_error("elimination_reason", format!("unknown reason {r:?}"))
                            })
                        })
                        .transpose()?,
                })
            })
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn settle_streak_round(
        &self,
        conn: &mut SqliteConnection,
        event_id: Uuid,
        round_number: u32,
        settled_at: OffsetDateTime,
        readings: &[Reading],
        pick_results: &[(Uuid, StreakPickOutcome, u64)],
        standings: &[StreakStanding],
        scores: &[EntryScore],
    ) -> Result<bool, sqlx::Error> {
        let already_settled: Option<Option<i64>> = sqlx::query_scalar(
            "SELECT settled_at FROM event_rounds WHERE event_id = ? AND round_number = ?",
        )
        .bind(event_id.to_string())
        .bind(i64::from(round_number))
        .fetch_optional(&mut *conn)
        .await?;
        if !matches!(already_settled, Some(None)) {
            return Ok(false);
        }
        for reading in readings {
            sqlx::query(
                "INSERT INTO round_readings (event_id, round_number, target, metric, baseline, observed)
                 VALUES (?, ?, ?, ?, ?, ?)
                 ON CONFLICT (event_id, round_number, target, metric) DO UPDATE SET
                    baseline = excluded.baseline,
                    observed = excluded.observed",
            )
            .bind(event_id.to_string())
            .bind(i64::from(round_number))
            .bind(&reading.target)
            .bind(&reading.metric)
            .bind(reading.baseline)
            .bind(reading.observed)
            .execute(&mut *conn)
            .await?;
        }
        for (entry_id, outcome, margin_tenths) in pick_results {
            sqlx::query(
                "UPDATE round_picks
                 SET outcome = ?, margin_tenths = ?
                 WHERE event_id = ? AND round_number = ? AND entry_id = ?",
            )
            .bind(outcome.as_str())
            .bind(i64::try_from(*margin_tenths).unwrap_or(i64::MAX))
            .bind(event_id.to_string())
            .bind(i64::from(round_number))
            .bind(entry_id.to_string())
            .execute(&mut *conn)
            .await?;
        }
        for s in standings {
            sqlx::query(
                "UPDATE streak_standings
                 SET alive = ?, strikes = ?, current_streak = ?, current_margin = ?,
                     best_streak = ?, best_margin = ?, eliminated_round = ?, elimination_reason = ?
                 WHERE event_id = ? AND entry_id = ?",
            )
            .bind(i64::from(s.alive))
            .bind(i64::from(s.strikes))
            .bind(i64::from(s.current_streak))
            .bind(i64::try_from(s.current_margin).unwrap_or(i64::MAX))
            .bind(i64::from(s.best_streak))
            .bind(i64::try_from(s.best_margin).unwrap_or(i64::MAX))
            .bind(s.eliminated_round.map(i64::from))
            .bind(s.elimination_reason.map(StreakEliminationReason::as_str))
            .bind(event_id.to_string())
            .bind(s.entry_id.to_string())
            .execute(&mut *conn)
            .await?;
        }
        self.update_entry_scores(conn, scores).await?;
        sqlx::query(
            "UPDATE event_rounds SET settled_at = ? WHERE event_id = ? AND round_number = ?",
        )
        .bind(settled_at.unix_timestamp())
        .bind(event_id.to_string())
        .bind(i64::from(round_number))
        .execute(&mut *conn)
        .await?;
        Ok(true)
    }
}

/// The SQL form of [`EventRecord::status`], and how many times it binds the
/// current time.
fn status_condition(status: EventStatus) -> (&'static str, usize) {
    match status {
        EventStatus::Signed => ("e.attestation IS NOT NULL", 0),
        EventStatus::Live => ("e.attestation IS NULL AND ? < e.start_observation_date", 1),
        EventStatus::Running => (
            "e.attestation IS NULL AND e.start_observation_date <= ? \
             AND ? < e.end_observation_date",
            2,
        ),
        EventStatus::Completed => (
            "e.attestation IS NULL AND e.end_observation_date <= ? \
             AND EXISTS (SELECT 1 FROM events_entries x WHERE x.event_id = e.id)",
            1,
        ),
    }
}

fn event_from_row(row: &SqliteRow) -> Result<EventRecord, sqlx::Error> {
    let salt: Vec<u8> = row.try_get("nonce_salt")?;
    let point: Vec<u8> = row.try_get("nonce_point")?;
    let attestation: Option<Vec<u8>> = row.try_get("attestation")?;
    let settled_without_entries_at: Option<i64> = row.try_get("settled_without_entries_at")?;
    Ok(EventRecord {
        id: uuid_column(row, "id")?,
        source: row.try_get("source")?,
        signing_date: timestamp(row.try_get("signing_date")?, "signing_date")?,
        start_observation_date: timestamp(
            row.try_get("start_observation_date")?,
            "start_observation_date",
        )?,
        end_observation_date: timestamp(
            row.try_get("end_observation_date")?,
            "end_observation_date",
        )?,
        locations: json_column(row, "locations")?,
        metrics: json_column(row, "metrics")?,
        number_of_values_per_entry: count_column(row, "number_of_values_per_entry")?,
        total_allowed_entries: count_column(row, "total_allowed_entries")?,
        number_of_places_win: count_column(row, "number_of_places_win")?,
        total_entries: count_column(row, "total_entries")?,
        nonce: EventNonce {
            salt: salt
                .as_slice()
                .try_into()
                .map_err(|error| decode_error("nonce_salt", error))?,
            point: Point::from_slice(&point).map_err(|error| decode_error("nonce_point", error))?,
        },
        coordinator_pubkey: row.try_get("coordinator_pubkey")?,
        attestation: attestation
            .map(|bytes| {
                MaybeScalar::from_slice(&bytes).map_err(|error| decode_error("attestation", error))
            })
            .transpose()?,
        unlisted: row.try_get("unlisted")?,
        settled_without_entries_at: settled_without_entries_at
            .map(|seconds| timestamp(seconds, "settled_without_entries_at"))
            .transpose()?,
        scoring_rules: {
            let rules: String = row.try_get("scoring_rules")?;
            ScoringRules::from_storage(&rules).ok_or_else(|| {
                decode_error("scoring_rules", format!("unknown scoring rules {rules:?}"))
            })?
        },
        streak: {
            let total_rounds: Option<i64> = row.try_get("streak_total_rounds")?;
            match total_rounds {
                Some(total_rounds) => {
                    let round_interval_secs: i64 = row
                        .try_get::<Option<i64>, _>("streak_round_interval_secs")?
                        .ok_or_else(|| {
                            decode_error(
                                "streak_round_interval_secs",
                                "missing round_interval_secs on streak event",
                            )
                        })?;
                    let observation_window_secs: i64 = row
                        .try_get::<Option<i64>, _>("streak_observation_window_secs")?
                        .ok_or_else(|| {
                            decode_error(
                                "streak_observation_window_secs",
                                "missing observation_window_secs on streak event",
                            )
                        })?;
                    let strikes_allowed: i64 = row
                        .try_get::<Option<i64>, _>("streak_strikes_allowed")?
                        .ok_or_else(|| {
                            decode_error(
                                "streak_strikes_allowed",
                                "missing strikes_allowed on streak event",
                            )
                        })?;
                    let pick_mode_str: String = row
                        .try_get::<Option<String>, _>("streak_pick_mode")?
                        .ok_or_else(|| {
                            decode_error("streak_pick_mode", "missing pick_mode on streak event")
                        })?;
                    let pick_mode =
                        StreakPickMode::from_storage(&pick_mode_str).ok_or_else(|| {
                            decode_error(
                                "streak_pick_mode",
                                format!("unknown streak pick mode {pick_mode_str:?}"),
                            )
                        })?;
                    Some(StreakConfig {
                        total_rounds: u32::try_from(total_rounds)
                            .map_err(|e| decode_error("streak_total_rounds", e))?,
                        round_interval_secs: u64::try_from(round_interval_secs)
                            .map_err(|e| decode_error("streak_round_interval_secs", e))?,
                        observation_window_secs: u64::try_from(observation_window_secs)
                            .map_err(|e| decode_error("streak_observation_window_secs", e))?,
                        strikes_allowed: u32::try_from(strikes_allowed)
                            .map_err(|e| decode_error("streak_strikes_allowed", e))?,
                        pick_mode,
                    })
                }
                None => None,
            }
        },
    })
}

/// A [`Line`] from a row with the `event_lines` or `line_fits` columns.
pub(super) fn line_from_row(row: &SqliteRow) -> Result<Line, sqlx::Error> {
    let level: String = row.try_get("level")?;
    Ok(Line {
        target: row.try_get("target")?,
        metric: row.try_get("metric")?,
        lower: row.try_get("lower")?,
        upper: row.try_get("upper")?,
        level: LineLevel::from_storage(&level)
            .ok_or_else(|| decode_error("level", format!("unknown line level {level:?}")))?,
        window_hours: row.try_get("window_hours")?,
        windows: row.try_get("windows")?,
        over: row.try_get("over")?,
        par: row.try_get("par")?,
        under: row.try_get("under")?,
        first_window: timestamp(row.try_get("first_window")?, "first_window")?,
        last_window: timestamp(row.try_get("last_window")?, "last_window")?,
        fitted_at: timestamp(row.try_get("fitted_at")?, "fitted_at")?,
    })
}

pub(super) fn decode_error(
    column: &str,
    error: impl Into<Box<dyn std::error::Error + Send + Sync + 'static>>,
) -> sqlx::Error {
    sqlx::Error::ColumnDecode {
        index: column.to_string(),
        source: error.into(),
    }
}

pub(super) fn timestamp(seconds: i64, column: &str) -> Result<OffsetDateTime, sqlx::Error> {
    OffsetDateTime::from_unix_timestamp(seconds).map_err(|error| decode_error(column, error))
}

fn count_column(row: &SqliteRow, column: &str) -> Result<usize, sqlx::Error> {
    let value: i64 = row.try_get(column)?;
    usize::try_from(value).map_err(|error| decode_error(column, error))
}

fn uuid_column(row: &SqliteRow, column: &str) -> Result<Uuid, sqlx::Error> {
    let value: String = row.try_get(column)?;
    Uuid::parse_str(&value).map_err(|error| decode_error(column, error))
}

fn json_column<T: DeserializeOwned>(row: &SqliteRow, column: &str) -> Result<T, sqlx::Error> {
    let bytes: Vec<u8> = row.try_get(column)?;
    serde_json::from_slice(&bytes).map_err(|error| decode_error(column, error))
}
