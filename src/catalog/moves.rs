//! Carry reversible marks across moves without persistent file IDs.

use rusqlite::{Connection, OptionalExtension, params};

use super::{Result, Token, review};

/// Record additions and disappearances together. A historical
/// duplicate must never absorb another file's decision.
pub(super) fn observe(db: &Connection, file: i64, original: bool) -> Result<()> {
    db.prepare_cached(
        "INSERT OR REPLACE INTO move_candidates(file,revision,volume,size,original)
         SELECT id,revision,volume,size,?2 FROM files WHERE id=?1",
    )?
    .execute(params![file, original])?;
    Ok(())
}

pub(super) fn finish_scan(db: &Connection) -> Result<()> {
    // Drop the entire comparison if a participant changes before
    // hashing finishes. Removing just one can make a tie look unique.
    db.execute_batch(
        "DELETE FROM move_candidates WHERE (batch,volume,size) IN (
            SELECT m.batch,m.volume,m.size FROM move_candidates m
            JOIN files f ON f.id=m.file
            WHERE f.revision<>m.revision OR f.missing<>m.original OR f.apple_double
         );
         DELETE FROM move_candidates WHERE batch=0 AND (volume,size) NOT IN (
            SELECT m.volume,m.size FROM move_candidates m JOIN files f ON f.id=m.file
            WHERE m.batch=0 GROUP BY m.volume,m.size
            HAVING COUNT(*) FILTER (WHERE NOT original AND file IN (SELECT id FROM eligible))>0
                AND COUNT(*) FILTER (WHERE original AND mark<>0)>0
                AND COUNT(*) FILTER (WHERE original AND digest IS NULL)=0
         );
         UPDATE move_candidates SET batch=(SELECT MAX(batch)+1 FROM move_candidates)
         WHERE batch=0;",
    )?;
    Ok(())
}

/// Wait for every possible destination before counting matches.
/// An identical replacement can inherit a mark, so a match here
/// never establishes the persistent file identity needed for Trash.
pub(super) fn after_hash(db: &Connection, file: i64) -> Result<bool> {
    let Some((batch, volume, size)) = db
        .prepare_cached(
            "SELECT batch,volume,size FROM move_candidates
             WHERE file=?1 AND batch>0 AND NOT original",
        )?
        .query_row([file], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .optional()?
    else {
        return Ok(false);
    };
    let group = params![batch, volume, size];
    let waiting: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM move_candidates m JOIN files f ON m.file=f.id
         WHERE batch=?1 AND m.volume=?2 AND m.size=?3 AND f.digest IS NULL)",
        group,
        |row| row.get(0),
    )?;
    if waiting {
        return Ok(false);
    }
    let mut query = db.prepare(
        "SELECT MAX(f.id) FILTER (WHERE NOT original),
                MAX(f.revision) FILTER (WHERE NOT original),
                MAX(f.mark) FILTER (WHERE original)
         FROM move_candidates m JOIN files f ON m.file=f.id
         WHERE batch=?1 AND m.volume=?2 AND m.size=?3
         GROUP BY f.digest HAVING COUNT(*)=2 AND SUM(original)=1
            AND SUM(decided)=0 AND COUNT(*) FILTER (WHERE f.links=1)=2
            AND COUNT(*) FILTER (WHERE original AND f.mark<>0)=1
            AND COUNT(*) FILTER (WHERE NOT original AND f.mark=0
                AND f.id IN (SELECT id FROM eligible))=1",
    )?;
    let mut rows = query.query(group)?;
    let mut changed = false;
    while let Some(row) = rows.next()? {
        let target = Token {
            id: row.get(0)?,
            revision: row.get(1)?,
            mark: review::Mark::Fresh,
        };
        review::write_mark(db, target, review::Mark::read(row.get(2)?)?)?;
        changed = true;
    }
    db.execute(
        "DELETE FROM move_candidates WHERE batch=?1 AND volume=?2 AND size=?3",
        group,
    )?;
    Ok(changed)
}
