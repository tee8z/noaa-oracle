-- no-transaction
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
        CHECK (scoring_rules IN ('fixed', 'lines', 'showdown', 'showdown_adjusted', 'streak')),
    settled_without_entries_at INTEGER,
    streak_total_rounds INTEGER,
    streak_round_interval_secs INTEGER,
    streak_observation_window_secs INTEGER,
    streak_strikes_allowed INTEGER,
    streak_pick_mode TEXT CHECK (streak_pick_mode IS NULL OR streak_pick_mode IN ('avoid_tail')),
    CHECK (start_observation_date < end_observation_date),
    CHECK (end_observation_date <= signing_date)
) STRICT;

INSERT INTO events_new SELECT * FROM events;

DROP TABLE events;
ALTER TABLE events_new RENAME TO events;

CREATE INDEX idx_events_unattested ON events(id) WHERE attestation IS NULL;

COMMIT;
PRAGMA foreign_keys = ON;
PRAGMA foreign_key_check;
