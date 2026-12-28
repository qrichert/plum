-- Leave unset filters distinct from an explicit zero size limit.
ALTER TABLE settings ADD COLUMN kind INTEGER;
ALTER TABLE settings ADD COLUMN minimum INTEGER;
ALTER TABLE settings ADD COLUMN maximum INTEGER;
ALTER TABLE settings ADD COLUMN duplicates_only INTEGER NOT NULL DEFAULT 0;

-- A null tab keeps the startup default until the first normal exit.
ALTER TABLE settings ADD COLUMN tab TEXT;
ALTER TABLE settings ADD COLUMN current_file INTEGER;
ALTER TABLE settings ADD COLUMN current_revision INTEGER;
ALTER TABLE settings ADD COLUMN skip_limit INTEGER;
ALTER TABLE settings ADD COLUMN playhead REAL;

PRAGMA user_version = 5;
