-- Match the player's initial level even when sound is muted.
ALTER TABLE settings ADD COLUMN volume REAL NOT NULL DEFAULT 100;

PRAGMA user_version = 7;
