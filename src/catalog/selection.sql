-- The normal queue contains verified files in the current selection.
CREATE TEMP TABLE eligible (
    id INTEGER PRIMARY KEY,
    size INTEGER NOT NULL,
    modified INTEGER,
    path BLOB NOT NULL,
    mark INTEGER NOT NULL,
    visited INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX largest ON eligible(size DESC, id) WHERE mark = 0;
CREATE INDEX newest ON eligible(modified DESC, id) WHERE mark = 0;
CREATE INDEX by_path ON eligible(path, id) WHERE mark = 0;
CREATE INDEX deferred ON eligible(mark) WHERE mark > 0;

-- Explicitly visited copies participate in history and Undo without
-- expanding the normal queue or changing the meaning of a full scan.
CREATE TEMP TABLE visited_copies (
    id INTEGER PRIMARY KEY,
    revision INTEGER NOT NULL
);
CREATE TEMP VIEW actionable AS
    SELECT f.* FROM files f WHERE f.missing = 0 AND (
        EXISTS (SELECT 1 FROM eligible e WHERE e.id = f.id) OR
        EXISTS (SELECT 1 FROM visited_copies c
                WHERE c.id = f.id AND c.revision = f.revision)
    );

-- Retry unreadable, excluded and offline targets on the next pass.
CREATE TEMP TABLE hash_blocked (id INTEGER PRIMARY KEY);
