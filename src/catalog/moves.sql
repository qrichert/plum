-- Batch zero collects arrivals until a scan finishes. Positive
-- batches keep comparisons separate across refreshes and restarts.
CREATE TABLE move_candidates (
    file INTEGER NOT NULL REFERENCES files(id),
    revision INTEGER NOT NULL,
    volume TEXT NOT NULL,
    size INTEGER NOT NULL,
    batch INTEGER NOT NULL DEFAULT 0,
    original INTEGER NOT NULL,
    decided INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (file, batch)
);
CREATE INDEX move_group ON move_candidates(batch, volume, size);

PRAGMA user_version = 12;
