-- Correction history survives a refresh, but never a replacement
-- or a new session. Skipped passes have their own visited flag.
CREATE TEMP TABLE seen (id INTEGER PRIMARY KEY, revision INTEGER NOT NULL);

-- The normal queue contains verified files in the current selection.
CREATE TEMP TABLE eligible (
    id INTEGER PRIMARY KEY,
    size INTEGER NOT NULL,
    modified INTEGER,
    path BLOB NOT NULL,
    kind INTEGER,
    mark INTEGER NOT NULL,
    visited INTEGER NOT NULL DEFAULT 0,
    seen INTEGER NOT NULL DEFAULT 0,
    -- PERF: Ascending keys let SQLite seek a whole tuple, including
    -- the ID tie-breaker. Bitwise inversion reverses every signed
    -- timestamp exactly, even the smallest one. Undated files go last.
    size_order INTEGER AS (-size),
    undated INTEGER AS (modified IS NULL),
    date_order INTEGER AS (coalesce(~modified, 0))
-- PERF: An alias for SQLite's rowid would exclude the ID from
-- tuple seeks and force a scan through ties.
) WITHOUT ROWID;
CREATE INDEX largest ON eligible(size_order, id) WHERE mark = 0 OR seen;
CREATE INDEX newest ON eligible(undated, date_order, id) WHERE mark = 0 OR seen;
CREATE INDEX by_path ON eligible(path, id) WHERE mark = 0 OR seen;
-- PERF: Cover filtered counts without fetching each pending row.
-- Keep ID first so size bounds do not displace the ordered indexes.
CREATE INDEX remaining ON eligible(id,kind,size,mark) WHERE mark = 0;
CREATE INDEX deferred ON eligible(mark) WHERE mark > 0;

-- Every known path counts, including copies on disconnected drives.
CREATE TEMP VIEW duplicates AS
    SELECT f.id,f.revision,f.mark,f.size,f.digest FROM files f
    WHERE f.missing=0 AND f.digest IS NOT NULL AND EXISTS (
        SELECT 1 FROM files c WHERE c.size=f.size AND c.digest=f.digest
        AND c.missing=0 AND c.id<>f.id
    );

-- Filters live for one connection. Keep the complete scan available
-- for saved files, Undo, and Trash even when Review hides a file.
CREATE TEMP TABLE review_filters (
    id INTEGER PRIMARY KEY,
    kind INTEGER,
    minimum INTEGER NOT NULL DEFAULT 0,
    maximum INTEGER,
    duplicates_only INTEGER NOT NULL DEFAULT 0
);
INSERT INTO review_filters(id) VALUES (1);

CREATE TEMP VIEW review_queue AS
    SELECT eligible.* FROM review_filters r CROSS JOIN eligible
    WHERE r.id=1 AND (r.kind IS NULL OR eligible.kind=r.kind)
      AND size>=r.minimum AND (r.maximum IS NULL OR size<=r.maximum)
      AND (NOT r.duplicates_only OR EXISTS (
          SELECT 1 FROM duplicates WHERE id=eligible.id
      ));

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
