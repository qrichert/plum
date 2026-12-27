-- Version 2 uses BLAKE3 for both the sample and the full digest.
ALTER TABLE files ADD COLUMN sample BLOB;
ALTER TABLE files ADD COLUMN digest BLOB;
ALTER TABLE settings ADD COLUMN hashing_paused INTEGER NOT NULL DEFAULT 0;

CREATE INDEX by_sample ON files(size, sample) WHERE missing = 0;
CREATE INDEX by_digest ON files(size, digest)
    WHERE missing = 0 AND digest IS NOT NULL;
CREATE INDEX pending ON files(id) WHERE missing = 0 AND digest IS NULL;

PRAGMA user_version = 2;
