-- no-transaction
-- Showdown scoring: allow `showdown` in `events.scoring_rules` and mark
-- each entry's 2x Captain pick on `entry_picks`.
--
-- SQLite cannot alter a table CHECK constraint in place, so `events` is rebuilt
-- using the standard 12-step table-alter procedure with foreign keys off so
-- child tables (`events_entries`, `event_readings`, `event_lines`,
-- `event_settlement_blocks`) keep their rows and references intact.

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
        CHECK (scoring_rules IN ('fixed', 'lines', 'showdown')),
    settled_without_entries_at INTEGER,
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

ALTER TABLE entry_picks ADD COLUMN captain INTEGER NOT NULL DEFAULT 0 CHECK (captain IN (0, 1));

COMMIT;

PRAGMA foreign_keys = ON;
PRAGMA foreign_key_check;
