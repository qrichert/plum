//! Keep selected paths until the reviewer leaves Rejected.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, Row, params};

use super::{
    Catalog, IndexedFile, Result, Saved, Token, copies::indexed_file, read_observation,
    review::Mark,
};
use crate::identity::{decode, encode, has_volume_id};
use crate::scan;

const WAITING_FOR_HASH: &str = "Waiting for duplicate detection to finish hashing this file.";

pub struct TrashTarget {
    pub item: IndexedFile,
    pub digest: Option<[u8; 32]>,
}

pub enum Selection {
    All,
    File(Token, PathBuf),
    Folder(Token, PathBuf),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CheckFailure {
    Folder,
    Unavailable,
    Changed,
    Unreadable,
}

impl CheckFailure {
    pub fn message(self) -> &'static str {
        match self {
            Self::Folder => "Folder changed or offline",
            Self::Unavailable => "File or drive unavailable",
            Self::Changed => "File changed · Refresh to review",
            Self::Unreadable => "Cannot verify file",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Rejection {
    pub drive: Totals,
    pub folder: Totals,
    pub size: u64,
    pub issue: Option<String>,
    pub failure: Option<String>,
    pub copies: Option<CopyCounts>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Totals {
    pub count: usize,
    pub bytes: u64,
    pub eligible: usize,
    // Keep the Trash confirmation limited to eligible selections.
    // Unmark also includes the blocked rows.
    pub blocked: usize,
    pub blocked_bytes: u64,
    pub selected: usize,
    pub selected_bytes: u64,
}

impl Totals {
    pub fn chosen(self) -> usize {
        self.selected + self.blocked
    }
}

#[derive(Clone, Copy, Debug)]
pub struct CopyCounts {
    pub group: usize,
    pub selected: usize,
    pub known: usize,
    pub outside: usize,
    pub linked: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Warnings {
    pub all_selected: usize,
    pub unverified: usize,
    pub unhashed: usize,
    pub excluded: usize,
}

impl Catalog {
    /// Group by native parent paths so a folder excludes nested albums.
    /// Only the current scan can establish eligibility for Trash.
    pub fn begin_rejections(&mut self) -> Result<()> {
        self.populate_rejections(true)
    }

    /// A late hash match can restore a Delete mark while this tab
    /// is open. Leave the user's current selection intact.
    pub fn populate_rejections(&mut self, reset: bool) -> Result<()> {
        let sources = self.sources()?;
        let tx = self.db.transaction()?;
        if reset {
            tx.execute_batch("DELETE FROM rejections; DELETE FROM rejection_copies;")?;
        }
        {
            let mut query = tx.prepare(
                "SELECT f.path,f.relative,f.volume,f.reliable,f.object,f.size,f.modified,
                 f.created,f.changed,f.links,f.id,f.revision,e.id IS NOT NULL,
                 CASE WHEN NOT f.reliable AND length(f.digest)=32 THEN f.digest END
                 FROM visible_files f LEFT JOIN eligible e ON e.id=f.id
                 WHERE f.mark<0 AND f.mark=-2 AND f.id NOT IN (SELECT id FROM rejections)",
            )?;
            let mut insert = tx.prepare(
                "INSERT INTO rejections(id,revision,path,volume,parent,size,available,issue,digest)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            )?;
            let mut rows = query.query([])?;
            while let Some(row) = rows.next()? {
                let file = read_observation(row)?;
                let parent = file
                    .path
                    .parent()
                    .ok_or("Deleted file has no parent folder.")?;
                let available = row.get::<_, bool>(12)?;
                let digest: Option<[u8; 32]> = row.get(13)?;
                let issue = if !available {
                    Some(if scan::selected(&file.path, &sources) {
                        "Offline or unavailable · Refresh to check again"
                    } else {
                        "Outside checked folders"
                    })
                } else if !file.reliable && !has_volume_id(&file.volume) {
                    Some("Available · Trash blocked\nPlum can’t verify the drive ID.")
                } else if !file.can_resume_exact_match()
                    || file.stamp.object.is_none()
                    || file.stamp.modified.is_none()
                    || (file.stamp.created.is_none() && file.stamp.changed.is_none())
                {
                    Some("Available · Trash blocked\nMissing file ID, timestamps or link count.")
                } else if !file.reliable && digest.is_none() {
                    Some(WAITING_FOR_HASH)
                } else {
                    None
                };
                insert.execute(params![
                    row.get_ref(10)?,
                    row.get_ref(11)?,
                    row.get_ref(0)?,
                    file.volume,
                    encode(parent),
                    file.stamp.size,
                    available,
                    issue,
                    digest,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn clear_rejections(&self) -> Result<()> {
        self.db
            .execute_batch("DELETE FROM rejections; DELETE FROM rejection_copies;")?;
        Ok(())
    }

    pub fn select_rejections(&self, target: &Selection, selected: bool) -> Result<()> {
        let (token, path) = match target {
            Selection::All => {
                self.db
                    .execute("UPDATE rejections SET selected=?1", [selected])?;
                return Ok(());
            }
            Selection::File(token, path) | Selection::Folder(token, path) => (token, path),
        };
        let condition = match target {
            Selection::Folder(..) => {
                "(volume,parent) IN
                (SELECT volume,parent FROM rejections WHERE id=?2 AND revision=?3 AND path=?4)"
            }
            _ => "id=?2 AND revision=?3 AND path=?4",
        };
        let changed = self.db.execute(
            &format!("UPDATE rejections SET selected=?1 WHERE {condition}"),
            params![selected, token.id, token.revision, encode(path)],
        )?;
        if changed == 0 {
            return Err("Selection unavailable. Refresh to check the folder.".into());
        }
        Ok(())
    }

    pub fn select_only_rejection(&self, item: Token, path: &Path) -> Result<()> {
        // Verify the live row before changing any selection. Offline
        // and unchecked files are still valid for Unmark.
        let changed = self.db.execute(
            "UPDATE rejections SET selected=(id=?1)
             WHERE (selected=1 OR id=?1) AND EXISTS (
                 SELECT 1 FROM rejections r JOIN visible_files f
                 ON f.id=r.id AND f.revision=r.revision AND f.path=r.path
                 WHERE r.id=?1 AND r.revision=?2 AND r.path=?3 AND f.mark=?4 AND f.mark=-2
             )",
            params![item.id, item.revision, encode(path), item.mark.value()],
        )?;
        if changed == 0 {
            return Err("The list of deleted files changed.".into());
        }
        Ok(())
    }

    pub fn unmark_selected(&mut self, expected: usize) -> Result<()> {
        let tx = self.db.transaction()?;
        // Use the same path and revision checks as Kept and Skipped.
        tx.execute("DELETE FROM saved_selection", [])?;
        let count = tx.execute(
            "INSERT INTO saved_selection(id,revision,path,mark)
             SELECT id,revision,path,-2 FROM rejections WHERE selected=1",
            [],
        )?;
        if count == 0 || count != expected {
            return Err("The selection changed. Refresh to try again.".into());
        }
        super::review::reset_selected_rows(&tx, expected)?;
        tx.execute_batch(
            "DELETE FROM trash_attempts WHERE file IN (SELECT id FROM rejections WHERE selected=1);
             DELETE FROM rejections WHERE selected=1;",
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn rejection_totals(&self) -> Result<Totals> {
        Ok(self.db.query_row(TOTALS, [], totals)?)
    }

    pub fn rejections(&self, offset: usize, limit: usize, inspecting: bool) -> Result<Vec<Saved>> {
        let filter = if inspecting { "WHERE r.selected=1" } else { "" };
        let mut query = self.db.prepare(&format!(
            "SELECT r.path,f.relative,r.volume,f.reliable,f.object,r.size,f.modified,
             f.created,f.changed,f.links,r.id,r.revision,r.parent,r.available,r.issue,r.selected,
             c.selected,c.known,c.outside,c.linked,c.rowid,a.error FROM rejections r
             JOIN files f ON f.id=r.id
             LEFT JOIN trash_attempts a ON a.file=r.id AND a.revision=r.revision AND a.path=r.path
             LEFT JOIN rejection_copies c ON c.size=r.size AND c.digest=f.digest
             {filter} ORDER BY r.volume,r.parent,r.path,r.id LIMIT ?1 OFFSET ?2"
        ))?;
        let mut rows = query.query(params![limit, offset])?;
        let mut result = Vec::new();
        // PERF: Count a group once per visible page, including its
        // members on other pages. The folder index covers both scopes.
        let chosen = if inspecting { "AND selected=1" } else { "" };
        let mut drive_query = self
            .db
            .prepare(&format!("{TOTALS} WHERE volume=?1 {chosen}"))?;
        let mut folder_query = self
            .db
            .prepare(&format!("{TOTALS} WHERE volume=?1 AND parent=?2 {chosen}"))?;
        let mut previous = None;
        let mut drive = Totals::default();
        let mut folder = Totals::default();
        while let Some(row) = rows.next()? {
            let file = read_observation(row)?;
            let parent = row.get::<_, Vec<u8>>(12)?;
            let key = (file.volume.clone(), parent);
            if previous
                .as_ref()
                .is_none_or(|(last, _)| *last != file.volume)
            {
                drive = drive_query.query_row([&file.volume], totals)?;
            }
            if previous.as_ref() != Some(&key) {
                folder = folder_query.query_row(params![file.volume, key.1], totals)?;
                previous = Some(key);
            }
            let issue: Option<String> = row.get(14)?;
            let copies = if let Some(selected) = row.get(16)? {
                Some(CopyCounts {
                    group: row.get(20)?,
                    selected,
                    known: row.get(17)?,
                    outside: row.get(18)?,
                    linked: row.get(19)?,
                })
            } else {
                None
            };
            let rejection = Rejection {
                drive,
                folder,
                size: file.stamp.size,
                issue,
                failure: row.get(21)?,
                copies,
            };
            result.push(Saved {
                token: Token {
                    id: row.get(10)?,
                    revision: row.get(11)?,
                    mark: Mark::Rejected,
                },
                file,
                available: row.get(13)?,
                selected: row.get(15)?,
                rejection: Some(rejection),
            });
        }
        Ok(result)
    }

    pub fn inspection_batch(&self, after: i64, limit: usize) -> Result<Vec<IndexedFile>> {
        Ok(self
            .db
            .prepare_cached(
                "SELECT f.path,f.relative,f.volume,f.reliable,f.object,f.size,f.modified,
             f.created,f.changed,f.links,f.id,f.revision,f.mark
             FROM rejections r CROSS JOIN visible_files f ON f.id=r.id
             WHERE r.selected=1 AND r.available AND r.issue IS NULL AND r.id>?1
             AND f.volume=r.volume AND f.path=r.path AND f.revision=r.revision AND f.mark=-2
             AND f.object IS NOT NULL AND f.modified IS NOT NULL
             AND (f.created IS NOT NULL OR f.changed IS NOT NULL)
             AND ((f.reliable AND r.digest IS NULL) OR
                 (NOT f.reliable AND f.digest=r.digest AND f.created IS NOT NULL
                  AND f.changed IS NOT NULL AND f.links IS NOT NULL))
             AND EXISTS (SELECT 1 FROM eligible WHERE id=r.id)
             ORDER BY r.id LIMIT ?2",
            )?
            .query_map(params![after, limit], indexed_file)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn exclude_rejection(&self, id: i64, failure: CheckFailure) -> Result<()> {
        self.db.execute(
            "UPDATE rejections SET issue=?2,available=0,changed=?3 WHERE id=?1 AND selected=1",
            params![id, failure.message(), failure == CheckFailure::Changed],
        )?;
        Ok(())
    }

    pub fn inspect_copies(&self) -> Result<Warnings> {
        self.db.execute(COUNT_COPIES, [])?;
        Ok(self.db.query_row(
            "SELECT (SELECT COUNT(*) FROM rejection_copies WHERE known>1 AND known=selected),
             (SELECT COUNT(*) FROM rejection_copies WHERE known>selected),
             COUNT(*) FILTER (WHERE r.issue IS NULL AND f.digest IS NULL),
             COUNT(r.issue) FROM rejections r CROSS JOIN visible_files f ON r.id=f.id WHERE r.selected=1",
            [],
            |row| {
                Ok(Warnings {
                    all_selected: row.get(0)?,
                    unverified: row.get(1)?,
                    unhashed: row.get(2)?,
                    excluded: row.get(3)?,
                })
            },
        )?)
    }

    /// Find a retained name that could establish access to a copy.
    /// The last scan alone cannot tell whether a drive is still here.
    pub fn retained_copy(&self, group: i64, after: i64) -> Result<Option<(i64, IndexedFile)>> {
        // PERF: Seek by group and file ID. Skip groups with no
        // candidates in checked folders without fetching their paths.
        Ok(self
            .db
            .prepare_cached(
                "SELECT f.path,f.relative,f.volume,f.reliable,f.object,f.size,f.modified,
                    f.created,f.changed,f.links,f.id,f.revision,f.mark,g.rowid
             FROM rejection_copies g CROSS JOIN visible_files f
             ON f.size=g.size AND f.digest=g.digest
             LEFT JOIN rejections r ON r.id=f.id
             WHERE g.rowid>=?1 AND g.known>g.selected+g.outside
             AND f.digest IS NOT NULL AND f.id>CASE WHEN g.rowid=?1 THEN ?2 ELSE 0 END
             AND f.reliable AND r.selected IS NOT 1 AND r.issue IS NULL
             AND EXISTS (SELECT 1 FROM eligible WHERE id=f.id)
             ORDER BY g.rowid,f.id LIMIT 1",
            )?
            .query_row(params![group, after], |row| {
                Ok((row.get(13)?, indexed_file(row)?))
            })
            .optional()?)
    }

    /// The worker is the sole writer. Commit just this attempt before
    /// checking the handle so a crash can never authorize a later file.
    pub fn next_trash(&self) -> Result<Option<TrashTarget>> {
        let Some(item) = self.inspection_batch(0, 1)?.pop() else {
            return Ok(None);
        };
        let digest = if item.file.reliable {
            None
        } else {
            Some(self.db.query_row(
                "SELECT digest FROM rejections WHERE id=?1",
                [item.token.id],
                |row| row.get(0),
            )?)
        };
        let started = self.db.execute(
            "INSERT INTO trash_attempts(file,revision,path) VALUES(?1,?2,?3)
             ON CONFLICT(file) DO UPDATE SET revision=excluded.revision,
             path=excluded.path,error=NULL WHERE error IS NOT NULL",
            params![item.token.id, item.token.revision, encode(&item.file.path)],
        )?;
        if started != 1 {
            return Err("An earlier move has no result. Reopen Plum to recover.".into());
        }
        Ok(Some(TrashTarget { item, digest }))
    }

    pub fn trash_failed(&mut self, item: &IndexedFile, reason: &str) -> Result<()> {
        let tx = self.db.transaction()?;
        let updated = tx.execute(
            "UPDATE trash_attempts SET error=?4
             WHERE file=?1 AND revision=?2 AND path=?3 AND error IS NULL",
            params![
                item.token.id,
                item.token.revision,
                encode(&item.file.path),
                reason
            ],
        )?;
        if updated != 1 {
            return Err("Cannot record the failed move. Reopen Plum to recover.".into());
        }
        tx.execute(
            "UPDATE rejections SET selected=0 WHERE id=?1",
            [item.token.id],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn trash_succeeded(&mut self, item: &IndexedFile) -> Result<()> {
        let id = item.token.id;
        let tx = self.db.transaction()?;
        // Preserve the digest before retiring this file. The result,
        // receipt and total must all roll back together on failure.
        tx.execute(
            "INSERT OR IGNORE INTO trash_receipts
             SELECT volume,relative,size,digest FROM files
             WHERE id=?1 AND digest IS NOT NULL",
            [id],
        )?;
        let target = params![id, item.token.revision, encode(&item.file.path)];
        if tx.execute(
            "DELETE FROM trash_attempts WHERE file=?1 AND revision=?2 AND path=?3 AND error IS NULL",
            target,
        )? != 1 || tx.execute(
            "UPDATE files SET missing=1,mark=0,sample=NULL,digest=NULL
             WHERE id=?1 AND revision=?2 AND path=?3 AND mark=-2 AND missing=0",
            target,
        )? != 1 {
            return Err("Cannot record the Trash move. Reopen Plum to recover.".into());
        }
        tx.execute(
            "UPDATE settings SET trashed_bytes=trashed_bytes+?1 WHERE id=1",
            [item.file.stamp.size],
        )?;
        tx.execute("DELETE FROM eligible WHERE id=?1", [id])?;
        tx.execute("DELETE FROM visited_copies WHERE id=?1", [id])?;
        tx.execute("DELETE FROM hash_blocked WHERE id=?1", [id])?;
        tx.execute("DELETE FROM rejections WHERE id=?1", [id])?;
        tx.commit()?;
        Ok(())
    }

    pub fn trashed_bytes(&self) -> Result<u64> {
        Ok(self
            .db
            .query_row("SELECT trashed_bytes FROM settings WHERE id=1", [], |row| {
                row.get(0)
            })?)
    }

    pub fn close_inspection(&self) -> Result<()> {
        self.db.execute_batch(
            "DELETE FROM rejection_copies;
             UPDATE rejections SET selected=0 WHERE selected=1 AND issue IS NOT NULL;",
        )?;
        Ok(())
    }
}

/// Complete a waiting selection without replacing an existing baseline
/// or clearing an earlier inspection failure.
pub(super) fn supply_digest(
    db: &Connection,
    item: &IndexedFile,
    digest: &[u8; 32],
) -> Result<bool> {
    Ok(db.execute(
        "UPDATE rejections SET digest=?1,issue=NULL
         WHERE id=?2 AND revision=?3 AND path=?4 AND volume=?5
         AND available AND digest IS NULL AND issue=?6",
        params![
            digest,
            item.token.id,
            item.token.revision,
            encode(&item.file.path),
            item.file.volume,
            WAITING_FOR_HASH,
        ],
    )? == 1)
}

/// The OS may have moved the file before Plum could save its result.
/// Retire that decision and its Undo history even if the same name
/// now exists. Only the next scan can establish what is there.
pub(super) fn recover(db: &mut Connection) -> Result<Option<PathBuf>> {
    let tx = db.transaction()?;
    let interrupted = tx
        .query_row(
            "SELECT path FROM trash_attempts WHERE error IS NULL",
            [],
            |row| Ok(decode(row.get(0)?)),
        )
        .optional()?;
    if interrupted.is_none() {
        return Ok(None);
    }
    tx.execute(
        "UPDATE files SET revision=revision+1,mark=0,sample=NULL,digest=NULL
         WHERE missing=0 AND mark=-2 AND (id,revision,path) IN
         (SELECT file,revision,path FROM trash_attempts WHERE error IS NULL)",
        [],
    )?;
    tx.execute("DELETE FROM trash_attempts WHERE error IS NULL", [])?;
    tx.commit()?;
    Ok(interrupted)
}

const TOTALS: &str = "SELECT COUNT(*),COALESCE(SUM(size),0),
    COUNT(*) FILTER (WHERE issue IS NULL),
    COUNT(*) FILTER (WHERE selected=1 AND issue IS NULL),
    COALESCE(SUM(size) FILTER (WHERE selected=1 AND issue IS NULL),0),
    COUNT(*) FILTER (WHERE selected=1 AND issue IS NOT NULL),
    COALESCE(SUM(size) FILTER (WHERE selected=1 AND issue IS NOT NULL),0)
    FROM rejections";

fn totals(row: &Row<'_>) -> rusqlite::Result<Totals> {
    Ok(Totals {
        count: row.get(0)?,
        bytes: row.get(1)?,
        eligible: row.get(2)?,
        selected: row.get(3)?,
        selected_bytes: row.get(4)?,
        blocked: row.get(5)?,
        blocked_bytes: row.get(6)?,
    })
}

// PERF: Drive both joins from the selection. Probe the digest index
// once per group, even when thousands of selected paths are identical.
// Only reliable object IDs on the same volume establish a hard link.
// Offline observations still count. A verified change disproves the
// cached match even if the catalog has yet to be refreshed.
// Insert duplicates first so their temporary row IDs number the
// groups from one across all pages of this inspection.
pub(super) const COUNT_COPIES: &str =
    "INSERT INTO rejection_copies(size,digest,selected,known,outside,linked)
     WITH chosen AS (
        SELECT f.size,f.digest,COUNT(*) AS selected
        FROM rejections r CROSS JOIN visible_files f ON f.id=r.id
        WHERE r.selected=1 AND r.issue IS NULL AND f.digest IS NOT NULL
        GROUP BY f.size,f.digest
     ), objects AS (
        SELECT g.size,g.digest,g.selected,COUNT(*) AS names,
               COUNT(*) FILTER (WHERE e.id IS NULL OR r.issue IS NOT NULL) AS outside
        FROM chosen g CROSS JOIN visible_files f ON f.size=g.size AND f.digest=g.digest
        LEFT JOIN eligible e ON e.id=f.id LEFT JOIN rejections r ON r.id=f.id
        WHERE f.digest IS NOT NULL AND r.changed IS NOT TRUE
        GROUP BY g.size,g.digest,f.volume,f.object,
                 CASE WHEN f.reliable=0 OR f.object IS NULL THEN f.id END
     )
     SELECT size,digest,selected,SUM(names),SUM(outside),MAX(names)>1
     FROM objects GROUP BY size,digest ORDER BY SUM(names)>1 DESC,size,digest";
