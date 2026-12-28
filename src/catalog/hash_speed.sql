-- Background leaves more bandwidth for other apps by default.
ALTER TABLE settings ADD COLUMN fast_hashing INTEGER NOT NULL DEFAULT 0;

PRAGMA user_version = 10;
