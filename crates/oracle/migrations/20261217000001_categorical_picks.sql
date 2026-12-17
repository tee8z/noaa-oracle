-- Expand `entry_picks.prediction` CHECK constraint to accept categorical
-- precipitation-phase picks (`dry`, `rain`, `mix`, `snow`) alongside numeric
-- `over`/`par`/`under` picks. SQLite cannot alter a table CHECK in place, so
-- `entry_picks` is rebuilt while preserving every existing row and constraint.

CREATE TABLE entry_picks_new (
    entry_id TEXT NOT NULL REFERENCES events_entries(id) ON DELETE CASCADE,
    position INTEGER NOT NULL,
    target TEXT NOT NULL,
    metric TEXT NOT NULL,
    prediction TEXT NOT NULL CHECK (prediction IN ('over', 'par', 'under', 'dry', 'rain', 'mix', 'snow')),
    captain INTEGER NOT NULL DEFAULT 0 CHECK (captain IN (0, 1)),
    PRIMARY KEY (entry_id, target, metric),
    UNIQUE (entry_id, position)
) STRICT;

INSERT INTO entry_picks_new (entry_id, position, target, metric, prediction, captain)
SELECT entry_id, position, target, metric, prediction, captain
FROM entry_picks;

DROP TABLE entry_picks;
ALTER TABLE entry_picks_new RENAME TO entry_picks;
