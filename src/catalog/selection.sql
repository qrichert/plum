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

-- A rename may preserve a revision. Keep the exact path shown when
-- selecting a rejection, including its original native encoding.
CREATE TEMP TABLE rejections (
    id INTEGER PRIMARY KEY,
    revision INTEGER NOT NULL,
    path BLOB NOT NULL,
    volume TEXT NOT NULL,
    parent BLOB NOT NULL,
    size INTEGER NOT NULL,
    available INTEGER NOT NULL,
    issue TEXT,
    changed INTEGER NOT NULL DEFAULT 0,
    selected INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX by_folder ON rejections(volume, parent, path, id);
CREATE INDEX chosen ON rejections(id) WHERE selected = 1;

CREATE TEMP TABLE rejection_copies (
    size INTEGER NOT NULL,
    digest BLOB NOT NULL,
    selected INTEGER NOT NULL,
    known INTEGER NOT NULL,
    outside INTEGER NOT NULL,
    linked INTEGER NOT NULL,
    PRIMARY KEY (size, digest)
);
