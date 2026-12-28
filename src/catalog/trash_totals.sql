-- Missing files alone cannot prove a successful move.
ALTER TABLE settings ADD COLUMN trashed_bytes INTEGER NOT NULL DEFAULT 0;

-- Keep only enough evidence to recognize a matching return.
-- Unhashed moves contribute to the total without a receipt.
CREATE TABLE trash_receipts (
    volume TEXT NOT NULL,
    relative BLOB NOT NULL,
    size INTEGER NOT NULL,
    digest BLOB NOT NULL,
    PRIMARY KEY (volume, relative, size, digest)
) WITHOUT ROWID;

PRAGMA user_version = 8;
