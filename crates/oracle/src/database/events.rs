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
        NewEvent, SettlementBlock, ValueOptions,
    },
    lines::{Line, LineLevel},
    scoring::{Pick, ScoringRules},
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
        e.settled_without_entries_at, COUNT(ee.id) AS total_entries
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
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO events (
                id, source, total_allowed_entries, number_of_places_win,
                number_of_values_per_entry, signing_date,
                start_observation_date, end_observation_date,
                nonce_salt, nonce_point, event_announcement,
                locations, metrics, coordinator_pubkey, unlisted, scoring_rules
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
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
        if self.add_event_entries(conn, event_id, entries).await? {
            Ok(SubmitEntriesOutcome::Added)
        } else {
            Ok(SubmitEntriesOutcome::AlreadySubmitted)
        }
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
        for entry in entries {
            sqlx::query("INSERT INTO events_entries (id, event_id) VALUES (?, ?)")
                .bind(entry.id.to_string())
                .bind(event_id.to_string())
                .execute(&mut *conn)
                .await?;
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
                MIN(CASE WHEN e.signing_date + ?1 > ?2 AND b.source_coverage IS NOT 1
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
