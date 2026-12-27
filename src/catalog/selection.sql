-- Only verified files in the current selection are actionable.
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
