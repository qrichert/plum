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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DuplicateTotals {
    pub extra_files: usize,
    pub duplicated: u64,
    pub recoverable: u64,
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
    id,revision,mark FROM visible_files WHERE size=?1 AND digest=?2
    AND id<>?3 AND id>?4 AND id<=?5";

pub(super) const PENDING: &str = "SELECT id FROM visible_files WHERE digest IS NULL
    AND id>?1 ORDER BY id LIMIT 64";

pub struct HashTotals {
    pub files: (usize, usize),
    pub completed_bytes: u64,
    pub total_bytes: u64,
}

#[derive(Debug, Eq, PartialEq)]
pub enum HashUpdate {
    Stale,
    Recorded,
    Moved,
    TrashReady,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HashSpeed {
    #[default]
    Background = 0,
    Fast = 1,
    Maximum = 2,
}

impl HashSpeed {
    pub fn limit_mib(self) -> Option<u32> {
        match self {
            Self::Background => Some(16),
            Self::Fast => Some(80),
            Self::Maximum => None,
        }
    }
}

impl Catalog {
    pub fn hash_speed(&self) -> Result<HashSpeed> {
        let speed: i64 =
            self.db
                .query_row("SELECT hash_speed FROM settings WHERE id=1", [], |row| {
                    row.get(0)
                })?;
        match speed {
            0 => Ok(HashSpeed::Background),
            1 => Ok(HashSpeed::Fast),
            2 => Ok(HashSpeed::Maximum),
            _ => Err("Unknown duplicate detection speed.".into()),
        }
    }

    pub fn set_hash_speed(&self, speed: HashSpeed) -> Result<()> {
        self.db.execute(
            "UPDATE settings SET hash_speed=?1 WHERE id=1",
            [speed as i64],
        )?;
        Ok(())
    }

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

    /// Count completed and total files and their logical sizes.
    pub fn hash_totals(&self) -> Result<HashTotals> {
        Ok(self.db.query_row(
            "SELECT count(digest),count(*),
             coalesce(sum(size) FILTER (WHERE digest IS NOT NULL),0),
             coalesce(sum(size),0) FROM visible_files",
            [],
            |row| {
                Ok(HashTotals {
                    files: (row.get(0)?, row.get(1)?),
                    completed_bytes: row.get(2)?,
                    total_bytes: row.get(3)?,
                })
            },
        )?)
    }

    /// Count all matching names but charge storage once per object.
    /// Two hard links and a separate copy add two names and one
    /// file's worth of duplicated bytes.
    pub fn duplicate_totals(&self, group: Option<CopyGroup>) -> Result<DuplicateTotals> {
        // PERF: Restrict the popup to one indexed digest before
        // grouping. Never limit the totals to the visible page.
        let filter = if group.is_some() {
            "AND f.size=?1 AND f.digest=?2"
        } else {
            ""
        };
        // One accessible object must survive. Prefer keeping one
        // whose other links are outside the verified selection, since
        // deleting the visible names alone cannot free that space.
        let mut query = self.db.prepare_cached(&format!(
            "WITH objects AS (
                SELECT f.size, f.digest, COUNT(*) AS names, COUNT(e.id) AS available,
                       MAX(f.links) AS links
                FROM visible_files f LEFT JOIN eligible e ON e.id=f.id
                WHERE f.digest IS NOT NULL {filter}
                GROUP BY f.size,f.digest,f.volume,f.object,
                         CASE WHEN f.reliable=0 OR f.object IS NULL THEN f.id END
            ), groups AS (
                SELECT size, SUM(names)-1 AS extra, COUNT(*)-1 AS duplicated,
                       MAX(0, MIN(COUNT(*) FILTER (WHERE available>0)-1,
                           COUNT(*) FILTER (WHERE available=names AND links<=names))) AS recoverable
                FROM objects GROUP BY size,digest HAVING SUM(names)>1
            )
            SELECT COALESCE(SUM(extra),0), COALESCE(SUM(size*duplicated),0),
                   COALESCE(SUM(size*recoverable),0) FROM groups"
        ))?;
        let read = |row: &Row<'_>| {
            Ok(DuplicateTotals {
                extra_files: row.get(0)?,
                duplicated: row.get(1)?,
                recoverable: row.get(2)?,
            })
        };
        Ok(match group {
            Some(group) => query.query_row(params![group.size, group.digest], read)?,
            None => query.query_row([], read)?,
        })
    }

    /// Start with the visible file and a bounded set of its peers.
    pub fn nearby_pending(&self, id: i64) -> Result<Vec<i64>> {
        let mut query = self.db.prepare_cached(
            "SELECT id FROM visible_files WHERE digest IS NULL
            AND size=(SELECT size FROM visible_files WHERE id=?1) AND id<>?1 LIMIT 63",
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
                "SELECT EXISTS(SELECT 1 FROM visible_files f
                 JOIN visible_files c ON c.size=f.size AND c.id<>f.id
                 WHERE f.id=?1 AND f.sample IS NULL AND f.digest IS NULL)",
            )?
            .query_row([id], |row| row.get(0))?)
    }

    pub fn sample_peer(&self, id: i64) -> Result<Option<i64>> {
        Ok(self
            .db
            .prepare_cached(
                "SELECT c.id FROM visible_files f
                 JOIN visible_files c ON c.size=f.size AND c.sample=f.sample
                 WHERE f.id=?1 AND c.id<>f.id LIMIT 1",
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
             id,revision,mark FROM visible_files WHERE id=?1 AND digest IS NULL
             AND id NOT IN (SELECT id FROM hash_blocked)",
            )?
            .query_row([id], indexed_file)
            .optional()?)
    }

    pub fn record_fingerprint(
        &mut self,
        job: &IndexedFile,
        result: &Fingerprint,
    ) -> Result<HashUpdate> {
        // This worker is the sole writer. A rename can keep a revision
        // while a decision can change the mark during a long read.
        let Some(current) = self.pending_file(job.token.id)? else {
            return Ok(HashUpdate::Stale);
        };
        if current.token.revision != job.token.revision || current.file != job.file {
            return Ok(HashUpdate::Stale);
        }
        let tx = self.db.transaction()?;
        tx.execute(
            "UPDATE files SET sample=?1,digest=?2 WHERE id=?3",
            params![result.sample, result.digest, job.token.id],
        )?;
        // A byte-identical replacement at the same location is
        // indistinguishable from a restore. Consume the receipt so
        // invalidating and recomputing a hash never debits it twice.
        if result.digest.is_some()
            && tx.execute(
                "DELETE FROM trash_receipts WHERE (volume,relative,size,digest) =
                 (SELECT volume,relative,size,digest FROM files WHERE id=?1)",
                [job.token.id],
            )? == 1
        {
            tx.execute(
                "UPDATE settings SET trashed_bytes=trashed_bytes-?1 WHERE id=1",
                [job.file.stamp.size],
            )?;
        }
        let mut update = HashUpdate::Recorded;
        if !current.file.reliable
            && let Some(digest) = &result.digest
        {
            if current.token.mark == Mark::Rejected
                && super::trash::supply_digest(&tx, &current, digest)?
            {
                update = HashUpdate::TrashReady;
            }
            // This hash can also settle a move for a different file.
            if super::moves::after_hash(&tx, current.token.id)? {
                update = HashUpdate::Moved;
            }
        }
        tx.commit()?;
        Ok(update)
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

    pub fn peer_count(&self, group: CopyGroup) -> Result<usize> {
        Ok(self
            .db
            .prepare_cached(
                "SELECT count(*) FROM visible_files WHERE size=?1 AND digest=?2 AND id<>?3",
            )?
            .query_row(params![group.size, group.digest, group.origin.id], |row| {
                row.get(0)
            })?)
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
            "SELECT max(id) FROM visible_files WHERE size=?1 AND digest=?2 AND id<>?3",
            params![group.size, group.digest, group.origin.id],
            |row| row.get(0),
        )?)
    }

    pub fn admit_copy(&self, token: Token) -> Result<()> {
        self.db.execute(
            "INSERT OR REPLACE INTO visited_copies(id,revision)
             SELECT id,revision FROM visible_files WHERE id=?1 AND revision=?2 AND mark=?3
             AND id NOT IN (SELECT id FROM eligible)",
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
