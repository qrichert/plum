-- Only the file about to move has an unfinished attempt. A recorded
-- error belongs to the reviewed name, even if a rename keeps its ID.
CREATE TABLE trash_attempts (
    file INTEGER PRIMARY KEY REFERENCES files(id),
    revision INTEGER NOT NULL,
    path BLOB NOT NULL,
    error TEXT
);

PRAGMA user_version = 3;
