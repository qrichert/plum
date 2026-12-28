//! Keep fingerprint evidence independent of review decisions.

use rusqlite::{OptionalExtension, Row, params};

use super::{Catalog, Result, Token, read_observation, review::Mark};
use crate::fingerprint::Fingerprint;
use crate::identity::Observation;

#[derive(Clone, Debug)]
pub struct IndexedFile {
    pub token: Token,
    pub file: Observation,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CopyGroup {
    pub origin: Token,
    size: u64,
    digest: [u8; 32],
}

impl CopyGroup {
    pub fn contains_same_content(self, other: Self) -> bool {
        self.size == other.size && self.digest == other.digest
    }
}

// PERF: SQLite appends the row ID to each index. Bound each page by
// that ID so a large group never needs an offset scan or a sort.
pub(super) const PEERS: &str =
    "SELECT path,relative,volume,reliable,object,size,modified,created,changed,links,
    id,revision,mark FROM files WHERE missing=0 AND size=?1 AND digest=?2
    AND id<>?3 AND id>?4 AND id<=?5";

pub(super) const PENDING: &str = "SELECT id FROM files WHERE missing=0 AND digest IS NULL
    AND id>?1 ORDER BY id LIMIT 64";

impl Catalog {
    pub fn hashing_paused(&self) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT hashing_paused FROM settings WHERE id=1",
            [],
            |row| row.get(0),
        )?)
    }

    pub fn pause_hashing(&self, paused: bool) -> Result<()> {
        self.db
            .execute("UPDATE settings SET hashing_paused=?1 WHERE id=1", [paused])?;
        Ok(())
    }

    pub fn hash_counts(&self) -> Result<(usize, usize)> {
        Ok(self.db.query_row(
            "SELECT count(digest),count(*) FROM files WHERE missing=0",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?)
    }

    /// Start with the visible file and a bounded set of its peers.
    pub fn nearby_pending(&self, id: i64) -> Result<Vec<i64>> {
        let mut query = self.db.prepare_cached(
            "SELECT id FROM files WHERE missing=0 AND digest IS NULL
            AND size=(SELECT size FROM files WHERE id=?1) AND id<>?1 LIMIT 63",
        )?;
        let mut ids = vec![id];
        for row in query.query_map([id], |row| row.get(0))? {
            ids.push(row?);
        }
        Ok(ids)
    }

    pub fn pending(&self, after: i64) -> Result<Vec<i64>> {
        Ok(self
            .db
            .prepare_cached(PENDING)?
            .query_map([after], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// A sample mismatch only lowers priority. Even a singleton needs
    /// a complete digest to recognize a future copy on another drive.
    pub fn needs_sample(&self, id: i64) -> Result<bool> {
        Ok(self
            .db
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM files f JOIN files c ON c.size=f.size AND c.id<>f.id
             WHERE f.id=?1 AND f.sample IS NULL AND f.digest IS NULL
             AND f.missing=0 AND c.missing=0)",
            )?
            .query_row([id], |row| row.get(0))?)
    }

    pub fn sample_peer(&self, id: i64) -> Result<Option<i64>> {
        Ok(self
            .db
            .prepare_cached(
                "SELECT c.id FROM files f JOIN files c ON c.size=f.size AND c.sample=f.sample
             WHERE f.id=?1 AND f.missing=0 AND c.missing=0 AND c.id<>f.id LIMIT 1",
            )?
            .query_row([id], |row| row.get(0))
            .optional()?)
    }

    pub fn restart_hashing(&self) -> Result<()> {
        self.db.execute("DELETE FROM hash_blocked", [])?;
        Ok(())
    }

    pub fn block_hash(&self, id: i64) -> Result<()> {
        self.db
            .execute("INSERT OR IGNORE INTO hash_blocked VALUES(?1)", [id])?;
        Ok(())
    }

    pub fn pending_file(&self, id: i64) -> Result<Option<IndexedFile>> {
        Ok(self
            .db
            .prepare_cached(
                "SELECT path,relative,volume,reliable,object,size,modified,created,changed,links,
             id,revision,mark FROM files WHERE id=?1 AND missing=0 AND digest IS NULL
             AND id NOT IN (SELECT id FROM hash_blocked)",
            )?
            .query_row([id], indexed_file)
            .optional()?)
    }

    pub fn record_fingerprint(&self, job: &IndexedFile, result: &Fingerprint) -> Result<bool> {
        // This worker is the sole writer. A rename can keep a revision
        // while a decision can change the mark during a long read.
        let Some(current) = self.pending_file(job.token.id)? else {
            return Ok(false);
        };
        if current.token.revision != job.token.revision || current.file != job.file {
            return Ok(false);
        }
        self.db.execute(
            "UPDATE files SET sample=?1,digest=?2 WHERE id=?3",
            params![result.sample, result.digest, job.token.id],
        )?;
        Ok(true)
    }

    /// Forget stale evidence without inferring a decision or absence.
    pub fn invalidate_fingerprint(&self, token: Token) -> Result<()> {
        self.db.execute(
            "UPDATE files SET sample=NULL,digest=NULL WHERE id=?1 AND revision=?2",
            params![token.id, token.revision],
        )?;
        Ok(())
    }

    pub fn has_duplicate(&self, id: i64) -> Result<bool> {
        Ok(self
            .db
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM duplicates WHERE id=?1)")?
            .query_row([id], |row| row.get(0))?)
    }

    pub fn copy_group(&self, origin: Token) -> Result<Option<CopyGroup>> {
        Ok(self
            .db
            .prepare_cached(
                "SELECT size,digest FROM duplicates WHERE id=?1 AND revision=?2 AND mark=?3",
            )?
            .query_row(
                params![origin.id, origin.revision, origin.mark.value()],
                |row| {
                    Ok(CopyGroup {
                        origin,
                        size: row.get(0)?,
                        digest: row.get(1)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn peers(
        &self,
        group: CopyGroup,
        after: i64,
        through: i64,
        limit: usize,
        backwards: bool,
    ) -> Result<Vec<IndexedFile>> {
        let order = if backwards { "DESC" } else { "ASC" };
        Ok(self
            .db
            .prepare_cached(&format!("{PEERS} ORDER BY id {order} LIMIT ?6"))?
            .query_map(
                params![
                    group.size,
                    group.digest,
                    group.origin.id,
                    after,
                    through,
                    limit
                ],
                indexed_file,
            )?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn last_peer(&self, group: CopyGroup) -> Result<i64> {
        Ok(self.db.query_row(
            "SELECT max(id) FROM files WHERE size=?1 AND digest=?2 AND missing=0 AND id<>?3",
            params![group.size, group.digest, group.origin.id],
            |row| row.get(0),
        )?)
    }

    pub fn admit_copy(&self, token: Token) -> Result<()> {
        self.db.execute(
            "INSERT OR REPLACE INTO visited_copies(id,revision)
             SELECT id,revision FROM files WHERE id=?1 AND revision=?2 AND mark=?3
             AND missing=0 AND id NOT IN (SELECT id FROM eligible)",
            params![token.id, token.revision, token.mark.value()],
        )?;
        Ok(())
    }
}

pub(super) fn indexed_file(row: &Row<'_>) -> rusqlite::Result<IndexedFile> {
    Ok(IndexedFile {
        token: Token {
            id: row.get(10)?,
            revision: row.get(11)?,
            mark: Mark::read(row.get(12)?)?,
        },
        file: read_observation(row)?,
    })
}
