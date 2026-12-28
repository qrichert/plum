-- Retain previously indexed metadata without treating it as media.
ALTER TABLE files ADD COLUMN apple_double INTEGER NOT NULL DEFAULT 0;

PRAGMA user_version = 9;
