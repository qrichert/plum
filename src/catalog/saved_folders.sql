-- Keep the native parent prefix length instead of storing another
-- copy of every path. Windows paths use UTF-16 bytes.
ALTER TABLE files ADD COLUMN parent_bytes INTEGER NOT NULL DEFAULT 0;

PRAGMA user_version = 13;
