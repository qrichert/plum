//! Own the durable index and the current selection on one worker.

mod copies;
mod moves;
mod review;
#[cfg(test)]
mod tests;
mod trash;

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::identity::{
    Observation, Stamp, Volume, check_directories, classify_change, decode, encode, has_volume_id,
    is_link,
};
use crate::scan::{Source, Status, media_kind};

pub use copies::{CopyGroup, DuplicateTotals, HashSpeed, HashUpdate, IndexedFile};
pub use review::{
    CopyAction, DuplicateExport, LibraryProgress, PreparedFolder, ReviewFilters, Saved, Sort,
    Token, format_size,
};
pub use trash::{CheckFailure, Rejection, Selection, Totals, Warnings};

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

pub struct Catalog {
    db: Connection,
    _lock: File,
    pub interrupted_trash: Option<PathBuf>,
}

impl Catalog {
    pub fn open(path: &Path) -> Result<Self> {
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.with_extension("lock"))?;
        lock.try_lock()
            .map_err(|error| format!("Cannot lock the library. Is Plum already open? {error}"))?;
        let mut db = Connection::open(path)?;
        db.pragma_update(None, "foreign_keys", true)?;
        let version: i64 = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        match version {
            0..=13 => {
                let tx = db.transaction()?;
                if version == 0 {
                    tx.execute_batch(include_str!("catalog/schema.sql"))?;
                }
                if version < 2 {
                    tx.execute_batch(include_str!("catalog/fingerprints.sql"))?;
                }
                if version < 3 {
                    tx.execute_batch(include_str!("catalog/trash.sql"))?;
                }
                if version < 4 {
                    tx.execute_batch(include_str!("catalog/grid.sql"))?;
                }
                if version < 5 {
                    tx.execute_batch(include_str!("catalog/session.sql"))?;
                }
                if version < 6 {
                    tx.execute_batch(include_str!("catalog/sound.sql"))?;
                }
                if version < 7 {
                    tx.execute_batch(include_str!("catalog/volume.sql"))?;
                }
                if version < 8 {
                    tx.execute_batch(include_str!("catalog/trash_totals.sql"))?;
                }
                if version < 9 {
                    tx.execute_batch(include_str!("catalog/apple_double.sql"))?;
                }
                if version < 10 {
                    tx.execute_batch(include_str!("catalog/hash_speed.sql"))?;
                }
                if version < 11 {
                    tx.execute_batch(include_str!("catalog/maximum_speed.sql"))?;
                }
                if version < 12 {
                    tx.execute_batch(include_str!("catalog/moves.sql"))?;
                }
                if version < 13 {
                    tx.execute_batch(include_str!("catalog/saved_folders.sql"))?;
                    backfill_parents(&tx)?;
                }
                tx.execute_batch(include_str!("catalog/folder_decisions.sql"))?;
                tx.commit()?;
            }
            14 => {}
            _ => {
                return Err(format!(
                    "Unsupported library version {version}. Update Plum to open it."
                )
                .into());
            }
        }
        // PERF: Saved skips include unavailable files outside the
        // review queue. This index also works with existing catalogs.
        db.execute_batch(
            "CREATE INDEX IF NOT EXISTS skipped ON files(mark) WHERE missing=0 AND mark>0;
             CREATE INDEX IF NOT EXISTS saved_folders
             ON files(volume,substr(path,1,parent_bytes),path,id)
             WHERE missing=0 AND (mark=-1 OR mark>0);",
        )?;
        db.execute_batch(include_str!("catalog/selection.sql"))?;
        load_folder_rules(&db)?;
        let interrupted_trash = trash::recover(&mut db)?;
        Ok(Self {
            db,
            _lock: lock,
            interrupted_trash,
        })
    }

    pub fn sources(&self) -> Result<Vec<Source>> {
        let mut query = self.db.prepare(
            "SELECT id,path,volume,relative,enabled,exclude,object FROM sources ORDER BY id",
        )?;
        let rows = query.query_map([], |row| {
            Ok(Source {
                id: row.get(0)?,
                path: decode(row.get(1)?),
                volume: row.get(2)?,
                relative: decode(row.get(3)?),
                enabled: row.get(4)?,
                exclude: row.get(5)?,
                object: row.get(6)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn add(&mut self, paths: &[PathBuf], exclude: bool) -> Result<()> {
        let sources = self.sources()?;
        let tx = self.db.transaction()?;
        for path in paths {
            let metadata = fs::symlink_metadata(path)?;
            if !metadata.is_dir() || is_link(&metadata) {
                return Err(
                    format!("Choose a folder rather than a link. {}", path.display()).into(),
                );
            }
            let path = path.canonicalize()?;
            let volume = Volume::read(&path)?;
            let root = volume.observe(&path, &fs::metadata(&path)?)?;
            if !exclude && root.reliable {
                // Rebinding a drive must also move its nested rules.
                // Otherwise a new mount path bypasses exclusions.
                for source in &sources {
                    if source.volume == root.volume
                        && let Ok(suffix) = source.relative.strip_prefix(&root.relative)
                        && source.path != path.join(suffix)
                    {
                        tx.execute(
                            "UPDATE sources SET path=?1 WHERE id=?2",
                            params![encode(&path.join(suffix)), source.id],
                        )?;
                    }
                }
            }
            tx.execute(
                "INSERT INTO sources(path,volume,relative,enabled,exclude,object)
                 VALUES(?1,?2,?3,1,?4,?5)
                 ON CONFLICT(volume,relative,exclude) DO UPDATE SET
                    path=excluded.path,enabled=1,object=excluded.object",
                params![
                    encode(&path),
                    root.volume,
                    encode(&root.relative),
                    exclude,
                    root.reliable.then_some(root.stamp.object).flatten()
                ],
            )?;
        }
        load_folder_rules(&tx)?;
        tx.commit()?;
        Ok(())
    }

    pub fn toggle(&mut self, id: i64, enabled: bool) -> Result<()> {
        let tx = self.db.transaction()?;
        tx.execute(
            "UPDATE sources SET enabled=?1 WHERE id=?2",
            params![enabled, id],
        )?;
        load_folder_rules(&tx)?;
        tx.commit()?;
        Ok(())
    }

    pub fn remove(&mut self, id: i64) -> Result<()> {
        let tx = self.db.transaction()?;
        tx.execute("DELETE FROM sources WHERE id=?1", [id])?;
        load_folder_rules(&tx)?;
        tx.commit()?;
        Ok(())
    }

    pub fn begin_scan(&self) -> Result<()> {
        self.db
            .execute_batch("DELETE FROM eligible; DELETE FROM visited_copies;")?;
        Ok(())
    }

    /// Drop the affected subtree from this review without changing
    /// decisions. The trailing separator distinguishes sibling names.
    pub fn withdraw(&self, root: &Path) -> Result<()> {
        self.db.execute(
            "DELETE FROM visited_copies WHERE id IN (SELECT f.id FROM visited_copies c
             JOIN files f ON f.id=c.id WHERE substr(f.path,1,length(?1))=?1)",
            [encode(&root.join(""))],
        )?;
        self.db.execute(
            "DELETE FROM eligible WHERE substr(path,1,length(?1))=?1",
            [encode(&root.join(""))],
        )?;
        Ok(())
    }

    pub fn merge(&mut self, batch: &[Observation]) -> Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        let tx = self.db.transaction()?;
        for item in batch {
            let id = merge_file(&tx, item)?;
            admit(&tx, id, &item.path)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// New sidecars need no catalog entry. Hide any known ones,
    /// including a preview pinned before this scan reached it.
    pub fn hide_sidecars(&mut self, files: &[Observation]) -> Result<()> {
        let tx = self.db.transaction()?;
        for file in files {
            let id: Option<i64> = tx
                .prepare_cached(
                    "UPDATE files SET apple_double=1
                 WHERE volume=?1 AND relative=?2 AND NOT apple_double RETURNING id",
                )?
                .query_row(params![file.volume, encode(&file.relative)], |row| {
                    row.get(0)
                })
                .optional()?;
            if let Some(id) = id {
                tx.execute("DELETE FROM eligible WHERE id=?1", [id])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Reconcile each completed walk independently. A nested root
    /// owns its subtree even when only its parent finished scanning.
    pub fn finish_scan(&mut self, sources: &[(Source, Option<Status>)]) -> Result<()> {
        let roots: Vec<_> = sources
            .iter()
            .filter(|(source, _)| source.enabled && !source.exclude)
            .map(|(source, status)| {
                let complete = matches!(status, Some(Status::Online | Status::Uncertain))
                    && has_volume_id(&source.volume)
                    && Some(source.known_root_status()) == *status;
                (source, complete)
            })
            .collect();
        if !roots.iter().any(|(_, complete)| *complete) {
            return Ok(());
        }
        let tx = self.db.transaction()?;
        {
            let mut query = tx.prepare(
                "SELECT id,path,volume,reliable FROM visible_files
                WHERE id NOT IN (SELECT id FROM eligible)",
            )?;
            let mut rows = query.query([])?;
            while let Some(row) = rows.next()? {
                let path = decode(row.get(1)?);
                let volume: String = row.get(2)?;
                let root = roots
                    .iter()
                    .filter(|(source, _)| path.starts_with(&source.path))
                    .max_by_key(|(source, _)| {
                        (source.path.as_os_str().len(), source.volume == volume)
                    });
                if let Some((source, true)) = root
                    && missing_under_root(&path, &source.path, &volume)
                {
                    if !row.get::<_, bool>(3)? {
                        moves::observe(&tx, row.get(0)?, true)?;
                    }
                    tx.execute(
                        "UPDATE files SET missing=1 WHERE id=?1",
                        [row.get::<_, i64>(0)?],
                    )?;
                    tx.execute(
                        "DELETE FROM trash_attempts WHERE file=?1",
                        [row.get::<_, i64>(0)?],
                    )?;
                }
            }
        }
        moves::finish_scan(&tx)?;
        tx.commit()?;
        Ok(())
    }

    /// Revalidate the exact revision the reviewer saw before use.
    pub fn verify(&self, token: Token) -> Result<Option<Observation>> {
        let Some(file) = self.lookup(token)? else {
            return Ok(None);
        };
        if Observation::read(&file.path).is_ok_and(|now| now == file) {
            return Ok(Some(file));
        }
        self.db
            .execute("DELETE FROM visited_copies WHERE id=?1", [token.id])?;
        self.db
            .execute("DELETE FROM eligible WHERE id=?1", [token.id])?;
        Ok(None)
    }

    pub fn lookup(&self, token: Token) -> Result<Option<Observation>> {
        Ok(self
            .db
            .query_row(
                "SELECT f.path,f.relative,f.volume,f.reliable,
                f.object,f.size,f.modified,f.created,f.changed,f.links
                FROM actionable f
                WHERE f.id=?1 AND f.revision=?2 AND f.mark=?3",
                params![token.id, token.revision, token.mark.value()],
                read_observation,
            )
            .optional()?)
    }

    /// Keep a verified preview available while the new walk catches up.
    pub fn pin(&self, token: Token, path: &Path) -> Result<()> {
        admit(&self.db, token.id, path)?;
        self.visit(token)?;
        Ok(())
    }
}

/// Keep path components intact in the platform's native encoding.
/// Match the volume-relative prefix too. A remounted drive can
/// still have saved files indexed under its previous mount point.
fn load_folder_rules(db: &Connection) -> Result<()> {
    db.execute("DELETE FROM folder_rules", [])?;
    let mut query = db
        .prepare("SELECT path,volume,relative,exclude FROM sources WHERE NOT exclude OR enabled")?;
    let mut insert =
        db.prepare("INSERT INTO folder_rules(path,volume,relative,exclude) VALUES(?1,?2,?3,?4)")?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        // A trailing separator distinguishes Trip from Tripod.
        let path = decode(row.get(0)?).join("");
        let relative = decode(row.get(2)?).join("");
        insert.execute(params![
            encode(&path),
            row.get_ref(1)?,
            encode(&relative),
            row.get_ref(3)?
        ])?;
    }
    Ok(())
}

/// Offline files must sort into their folders before the next scan.
fn backfill_parents(db: &Connection) -> Result<()> {
    let mut files = db.prepare("SELECT id,path FROM files ORDER BY id")?;
    let mut update = db.prepare("UPDATE files SET parent_bytes=?1 WHERE id=?2")?;
    let mut rows = files.query([])?;
    while let Some(row) = rows.next()? {
        let path = decode(row.get(1)?);
        update.execute(params![parent_bytes(&path), row.get_ref(0)?])?;
    }
    Ok(())
}

fn merge_file(db: &Connection, file: &Observation) -> Result<i64> {
    let relative = encode(&file.relative);
    let path = encode(&file.path);
    let stamp = &file.stamp;
    let previous = db
        .prepare_cached(
            "SELECT id,missing OR apple_double,reliable,path,object,size,modified,created,changed,links
            FROM files WHERE volume=?1 AND relative=?2",
        )?
        .query_row(params![file.volume, relative], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, bool>(1)?,
                row.get::<_, bool>(2)?,
                row.get::<_, Vec<u8>>(3)?,
                read_stamp(row)?,
            ))
        })
        .optional()?;
    let arrival = previous.as_ref().is_none_or(|(_, missing, ..)| *missing);
    let (existing, unchanged) = if let Some((id, missing, reliable, old_path, old)) = previous {
        let same = !missing && file.reliable && reliable && classify_change(&old, stamp, false);
        // PERF: A refresh of unchanged files only touches the temporary
        // selection. Avoid rewriting the persistent catalog.
        if !missing
            && old == *stamp
            && old_path == path
            && (same || (!reliable && !file.reliable && file.can_resume_exact_match()))
        {
            return Ok(id);
        }
        (Some(id), same)
    } else {
        let moved = move_candidate(db, file)?;
        (moved, moved.is_some())
    };
    let id = db
        .prepare_cached(
            "INSERT INTO files
            (id,volume,relative,path,reliable,object,size,modified,created,changed,links,parent_bytes)
            VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
            ON CONFLICT(id) DO UPDATE SET relative=excluded.relative,path=excluded.path,
            parent_bytes=excluded.parent_bytes,
            reliable=excluded.reliable,object=excluded.object,size=excluded.size,
            modified=excluded.modified,created=excluded.created,changed=excluded.changed,
            links=excluded.links,missing=0,apple_double=0,revision=revision+(NOT ?13),
            sample=CASE WHEN ?13 AND changed IS excluded.changed THEN sample END,
            digest=CASE WHEN ?13 AND changed IS excluded.changed THEN digest END,
            mark=CASE WHEN ?13 THEN mark ELSE 0 END RETURNING id",
        )?
        .query_row(
            params![
                existing,
                file.volume,
                relative,
                path,
                file.reliable,
                stamp.object,
                stamp.size,
                stamp.modified,
                stamp.created,
                stamp.changed,
                stamp.links,
                parent_bytes(&file.path),
                unchanged
            ],
            |row| row.get(0),
        )?;
    if arrival && !file.reliable && has_volume_id(&file.volume) {
        moves::observe(db, id, false)?;
    }
    if existing.is_some() {
        db.prepare_cached("DELETE FROM trash_attempts WHERE file=?1 AND (NOT ?2 OR path<>?3)")?
            .execute(params![id, unchanged, path])?;
    }
    Ok(id)
}

fn parent_bytes(path: &Path) -> usize {
    path.parent().map_or(0, |parent| encode(parent).len())
}

fn move_candidate(db: &Connection, file: &Observation) -> Result<Option<i64>> {
    if !file.reliable || file.stamp.links != Some(1) || file.stamp.object.is_none() {
        return Ok(None);
    }
    let mut query = db.prepare_cached(
        "SELECT id,path,volume,reliable,object,size,modified,created,changed,links
        FROM files WHERE volume=?1 AND object=?2 AND missing=0 AND NOT apple_double LIMIT 2",
    )?;
    let mut rows = query.query(params![file.volume, file.stamp.object])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let id = row.get(0)?;
    let path = decode(row.get(1)?);
    let old = read_stamp(row)?;
    if row.get::<_, bool>(3)?
        && rows.next()?.is_none()
        && classify_change(&old, &file.stamp, true)
        && confirmed_absent(&path, &file.volume)
    {
        return Ok(Some(id));
    }
    Ok(None)
}

/// A whole album can disappear. Only the nearest existing parent
/// can identify its drive, and a missing mount must never count as
/// proof that files on the disconnected drive have gone.
fn missing_under_root(mut path: &Path, root: &Path, volume: &str) -> bool {
    while let Some(parent) = path.parent().filter(|parent| parent.starts_with(root)) {
        match check_directories(parent) {
            Ok(()) => return confirmed_absent(path, volume),
            Err(error) if error.kind() == io::ErrorKind::NotFound => path = parent,
            Err(_) => return false,
        }
    }
    false
}

fn confirmed_absent(path: &Path, volume: &str) -> bool {
    fs::symlink_metadata(path).is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
        && path.parent().is_some_and(|parent| {
            Volume::read(parent).is_ok_and(|old| has_volume_id(&old.key) && old.key == volume)
        })
}

fn read_observation(row: &Row<'_>) -> rusqlite::Result<Observation> {
    Ok(Observation {
        path: decode(row.get(0)?),
        relative: decode(row.get(1)?),
        volume: row.get(2)?,
        reliable: row.get(3)?,
        stamp: read_stamp(row)?,
    })
}

fn read_stamp(row: &Row<'_>) -> rusqlite::Result<Stamp> {
    Ok(Stamp {
        object: row.get(4)?,
        size: row.get(5)?,
        modified: row.get(6)?,
        created: row.get(7)?,
        changed: row.get(8)?,
        links: row.get(9)?,
    })
}

fn admit(db: &Connection, id: i64, path: &Path) -> Result<()> {
    db.prepare_cached(
        "INSERT INTO eligible(id,size,modified,path,kind,mark,seen)
        SELECT id,size,modified,path,?2,mark,
        EXISTS(SELECT 1 FROM seen s WHERE s.id=f.id AND s.revision=f.revision)
        FROM visible_files f WHERE id=?1
        ON CONFLICT(id) DO UPDATE SET size=excluded.size,modified=excluded.modified,
        path=excluded.path,kind=excluded.kind,mark=excluded.mark,seen=excluded.seen",
    )?
    .execute(params![id, media_kind(path).map(|kind| kind as i64)])?;
    Ok(())
}
