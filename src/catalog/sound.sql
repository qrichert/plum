-- Keep the engine muted until a reviewer chooses to hear audio.
ALTER TABLE settings ADD COLUMN sound_enabled INTEGER NOT NULL DEFAULT 0;

PRAGMA user_version = 6;
