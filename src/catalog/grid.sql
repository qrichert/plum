-- Default to the list until a reviewer asks for thumbnails.
ALTER TABLE settings ADD COLUMN grid_view INTEGER NOT NULL DEFAULT 0;

PRAGMA user_version = 4;
