-- no-transaction
-- Streak / Survivor multi-round scoring: allow `streak` in `events.scoring_rules`,
-- store season schedule parameters on `events`, and add per-round tables for
-- weekly pick submission, frozen round lines, round readings, and player standings.
--
-- SQLite cannot alter a table CHECK constraint in place, so `events` is rebuilt
-- using the standard 12-step table-alter procedure with foreign keys off so
-- child tables keep their rows and references intact.

PRAGMA foreign_keys = OFF;

BEGIN IMMEDIATE;

CREATE TABLE events_new (
    id TEXT PRIMARY KEY NOT NULL,
    source TEXT NOT NULL,
    total_allowed_entries INTEGER NOT NULL CHECK (total_allowed_entries > 1),
    number_of_places_win INTEGER NOT NULL
        CHECK (number_of_places_win > 0 AND number_of_places_win < total_allowed_entries),
    number_of_values_per_entry INTEGER NOT NULL CHECK (number_of_values_per_entry > 0),
    signing_date INTEGER NOT NULL,
    start_observation_date INTEGER NOT NULL,
    end_observation_date INTEGER NOT NULL,
    nonce_salt BLOB NOT NULL CHECK (length(nonce_salt) = 32),
    nonce_point BLOB NOT NULL CHECK (length(nonce_point) = 33),
    event_announcement BLOB NOT NULL,
    locations TEXT NOT NULL,
    metrics TEXT NOT NULL,
    coordinator_pubkey TEXT NOT NULL,
    attestation BLOB CHECK (attestation IS NULL OR length(attestation) = 32),
    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
    updated_at INTEGER NOT NULL DEFAULT (unixepoch()),
    unlisted INTEGER NOT NULL DEFAULT 0 CHECK (unlisted IN (0, 1)),
    scoring_rules TEXT NOT NULL DEFAULT 'fixed'
        CHECK (scoring_rules IN ('fixed', 'lines', 'showdown', 'streak')),
    settled_without_entries_at INTEGER,
    streak_total_rounds INTEGER,
    streak_round_interval_secs INTEGER,
    streak_observation_window_secs INTEGER,
    streak_strikes_allowed INTEGER,
    streak_pick_mode TEXT CHECK (streak_pick_mode IS NULL OR streak_pick_mode IN ('avoid_tail')),
    CHECK (start_observation_date < end_observation_date),
    CHECK (end_observation_date <= signing_date)
) STRICT;

INSERT INTO events_new (
    id, source, total_allowed_entries, number_of_places_win, number_of_values_per_entry,
    signing_date, start_observation_date, end_observation_date, nonce_salt, nonce_point,
    event_announcement, locations, metrics, coordinator_pubkey, attestation,
    created_at, updated_at, unlisted, scoring_rules, settled_without_entries_at
)
SELECT
    id, source, total_allowed_entries, number_of_places_win, number_of_values_per_entry,
    signing_date, start_observation_date, end_observation_date, nonce_salt, nonce_point,
    event_announcement, locations, metrics, coordinator_pubkey, attestation,
    created_at, updated_at, unlisted, scoring_rules, settled_without_entries_at
FROM events;

DROP TABLE events;
ALTER TABLE events_new RENAME TO events;

CREATE INDEX idx_events_unattested ON events(id) WHERE attestation IS NULL;

CREATE TABLE event_rounds (
    event_id TEXT NOT NULL,
    round_number INTEGER NOT NULL CHECK (round_number >= 1),
    open_at INTEGER NOT NULL,
    start_observation_date INTEGER NOT NULL,
    end_observation_date INTEGER NOT NULL,
    settled_at INTEGER,
    PRIMARY KEY (event_id, round_number),
    FOREIGN KEY (event_id) REFERENCES events(id) ON DELETE CASCADE,
    CHECK (open_at <= start_observation_date),
    CHECK (start_observation_date < end_observation_date)
) STRICT;

CREATE TABLE round_lines (
    event_id TEXT NOT NULL,
    round_number INTEGER NOT NULL,
    target TEXT NOT NULL,
    metric TEXT NOT NULL,
    lower REAL NOT NULL,
    upper REAL NOT NULL,
    level TEXT NOT NULL CHECK (level IN ('station', 'pooled')),
    window_hours INTEGER NOT NULL,
    windows INTEGER NOT NULL,
    over INTEGER NOT NULL,
    par INTEGER NOT NULL,
    under INTEGER NOT NULL,
    first_window INTEGER NOT NULL,
    last_window INTEGER NOT NULL,
    fitted_at INTEGER NOT NULL,
    PRIMARY KEY (event_id, round_number, target, metric),
    FOREIGN KEY (event_id, round_number)
        REFERENCES event_rounds(event_id, round_number) ON DELETE CASCADE
) STRICT;

CREATE TABLE round_picks (
    event_id TEXT NOT NULL,
    round_number INTEGER NOT NULL,
    entry_id TEXT NOT NULL,
    target TEXT NOT NULL,
    metric TEXT NOT NULL,
    prediction TEXT NOT NULL CHECK (prediction IN ('not_under', 'not_over')),
    submitted_at INTEGER NOT NULL,
    outcome TEXT NOT NULL DEFAULT 'pending'
        CHECK (outcome IN ('pending', 'win', 'loss', 'push')),
    margin_tenths INTEGER NOT NULL DEFAULT 0 CHECK (margin_tenths >= 0),
    PRIMARY KEY (event_id, round_number, entry_id),
    FOREIGN KEY (event_id, round_number)
        REFERENCES event_rounds(event_id, round_number) ON DELETE CASCADE,
    FOREIGN KEY (entry_id) REFERENCES events_entries(id) ON DELETE CASCADE
) STRICT;

CREATE TABLE round_readings (
    event_id TEXT NOT NULL,
    round_number INTEGER NOT NULL,
    target TEXT NOT NULL,
    metric TEXT NOT NULL,
    baseline REAL,
    observed REAL,
    PRIMARY KEY (event_id, round_number, target, metric),
    FOREIGN KEY (event_id, round_number)
        REFERENCES event_rounds(event_id, round_number) ON DELETE CASCADE
) STRICT;

CREATE TABLE streak_standings (
    event_id TEXT NOT NULL,
    entry_id TEXT NOT NULL,
    alive INTEGER NOT NULL DEFAULT 1 CHECK (alive IN (0, 1)),
    strikes INTEGER NOT NULL DEFAULT 0 CHECK (strikes >= 0),
    current_streak INTEGER NOT NULL DEFAULT 0 CHECK (current_streak >= 0),
    current_margin INTEGER NOT NULL DEFAULT 0 CHECK (current_margin >= 0),
    best_streak INTEGER NOT NULL DEFAULT 0 CHECK (best_streak >= 0),
    best_margin INTEGER NOT NULL DEFAULT 0 CHECK (best_margin >= 0),
    eliminated_round INTEGER,
    elimination_reason TEXT
        CHECK (elimination_reason IS NULL OR elimination_reason IN ('loss', 'missed_pick')),
    PRIMARY KEY (event_id, entry_id),
    FOREIGN KEY (event_id) REFERENCES events(id) ON DELETE CASCADE,
    FOREIGN KEY (entry_id) REFERENCES events_entries(id) ON DELETE CASCADE
) STRICT;

COMMIT;

PRAGMA foreign_keys = ON;
PRAGMA foreign_key_check;
