CREATE TABLE sources (
    id INTEGER PRIMARY KEY,
    path BLOB NOT NULL,
    volume TEXT NOT NULL,
    relative BLOB NOT NULL,
    object BLOB,
    enabled INTEGER NOT NULL,
    exclude INTEGER NOT NULL,
    UNIQUE (volume, relative, exclude)
);

CREATE TABLE settings (
    id INTEGER PRIMARY KEY,
    ordering TEXT NOT NULL
);
INSERT INTO settings VALUES (1, 'largest');

CREATE TABLE files (
    id INTEGER PRIMARY KEY,
    revision INTEGER NOT NULL DEFAULT 1,
    volume TEXT NOT NULL,
    relative BLOB NOT NULL,
    path BLOB NOT NULL,
    reliable INTEGER NOT NULL,
    object BLOB,
    size INTEGER NOT NULL,
    modified INTEGER,
    created INTEGER,
    changed INTEGER,
    links INTEGER,
    missing INTEGER NOT NULL DEFAULT 0,
    mark INTEGER NOT NULL DEFAULT 0,
    UNIQUE (volume, relative)
);
CREATE INDEX identity ON files(volume, object);
CREATE INDEX reviewed ON files(mark, path) WHERE missing = 0 AND mark < 0;

-- A new skip must sort after the current pass even after Undo.
CREATE TABLE actions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    file INTEGER NOT NULL REFERENCES files(id),
    revision INTEGER NOT NULL,
    before_mark INTEGER NOT NULL,
    after_mark INTEGER NOT NULL
);

PRAGMA user_version = 1;
