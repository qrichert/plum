//! Update decisions, undo history and the current queue atomically.

use std::cmp::Ordering;
use std::io::Write;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter, types::Value};

use super::{Catalog, IndexedFile, Rejection, Result, copies::indexed_file};
use crate::identity::{Observation, decode, encode};
use crate::review::Decision;
use crate::scan::{self, MediaKind, Source};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyAction {
    KeepCurrent,
    DeleteAll,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DuplicateExport {
    All,
    OmitFirst,
    OmitShallowest,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Sort {
    #[default]
    Largest,
    Newest,
    Path,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReviewFilters {
    pub kind: Option<MediaKind>,
    minimum: Option<i64>,
    maximum: Option<i64>,
    pub duplicates_only: bool,
}

impl ReviewFilters {
    pub fn parse(
        kind: Option<MediaKind>,
        minimum: &str,
        maximum: &str,
        duplicates_only: bool,
    ) -> std::result::Result<Self, &'static str> {
        let minimum = parse_mb(minimum)?;
        let maximum = parse_mb(maximum)?;
        if let (Some(min), Some(max)) = (minimum, maximum)
            && min > max
        {
            return Err("Minimum size exceeds maximum size.");
        }
        Ok(Self {
            kind,
            minimum,
            maximum,
            duplicates_only,
        })
    }

    pub fn minimum_mb(self) -> String {
        format_mb(self.minimum)
    }

    pub fn maximum_mb(self) -> String {
        format_mb(self.maximum)
    }
}

/// Convert decimal MB to whole bytes without rounding a boundary.
/// For example, 1.000001 MB is exactly 1,000,001 bytes.
fn parse_mb(input: &str) -> std::result::Result<Option<i64>, &'static str> {
    let input = input.trim();
    if input.is_empty() {
        return Ok(None);
    }
    let (whole, fraction) = input.split_once(['.', ',']).unwrap_or((input, ""));
    if (whole.is_empty() && fraction.is_empty())
        || !whole
            .bytes()
            .chain(fraction.bytes())
            .all(|b| b.is_ascii_digit())
        || fraction.len() > 6
    {
        return Err("Use a non-negative size with up to 6 decimal places.");
    }
    format!("{whole}{fraction:0<6}")
        .parse()
        .map(Some)
        .map_err(|_| "Size is too large.")
}

fn format_mb(bytes: Option<i64>) -> String {
    let Some(bytes) = bytes else {
        return String::new();
    };
    format!("{}.{:06}", bytes / 1_000_000, bytes % 1_000_000)
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_owned()
}

#[derive(Clone, Copy)]
pub(super) enum Neighbor {
    Pending,
    Next,
    Previous,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Token {
    pub id: i64,
    pub revision: i64,
    pub(super) mark: Mark,
}

#[derive(Debug, PartialEq, Eq)]
pub struct PreparedFolder {
    pub origin: Token,
    pub folder: PathBuf,
    pub decision: Decision,
    pub recursive: bool,
    pub files: Vec<Token>,
    pub bytes: u64,
}

impl Token {
    pub const fn decision(self) -> Option<Decision> {
        match self.mark {
            Mark::Fresh => None,
            Mark::Kept => Some(Decision::Keep),
            Mark::Rejected => Some(Decision::Delete),
            Mark::Skipped(_) => Some(Decision::Skip),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mark {
    Fresh,
    Kept,
    Rejected,
    Skipped(i64),
}

#[derive(Clone, Debug)]
pub struct Saved {
    pub token: Token,
    pub file: Observation,
    pub available: bool,
    pub selected: bool,
    pub rejection: Option<Rejection>,
}

pub struct Counts {
    pub remaining: usize,
    pub remaining_bytes: u64,
    pub skipped: usize,
    pub kept: usize,
    pub rejected: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LibraryProgress {
    pub total_bytes: u64,
    pub remaining_bytes: u64,
    pub total: u64,
    pub treated: u64,
    pub skipped: u64,
}

pub struct ResumePoint {
    pub item: IndexedFile,
    pub pass: Option<i64>,
    pub seconds: Option<f64>,
}

impl Catalog {
    pub fn sort(&self) -> Result<Sort> {
        let ordering: String =
            self.db
                .query_row("SELECT ordering FROM settings WHERE id=1", [], |row| {
                    row.get(0)
                })?;
        match ordering.as_str() {
            "largest" => Ok(Sort::Largest),
            "newest" => Ok(Sort::Newest),
            "path" => Ok(Sort::Path),
            _ => Err("Unknown sort order".into()),
        }
    }

    pub fn set_sort(&self, sort: Sort) -> Result<()> {
        let ordering = match sort {
            Sort::Largest => "largest",
            Sort::Newest => "newest",
            Sort::Path => "path",
        };
        self.db
            .execute("UPDATE settings SET ordering=?1 WHERE id=1", [ordering])?;
        Ok(())
    }

    pub fn grid_view(&self) -> Result<bool> {
        Ok(self
            .db
            .query_row("SELECT grid_view FROM settings WHERE id=1", [], |row| {
                row.get(0)
            })?)
    }

    pub fn set_grid_view(&self, enabled: bool) -> Result<()> {
        self.db
            .execute("UPDATE settings SET grid_view=?1 WHERE id=1", [enabled])?;
        Ok(())
    }

    pub fn sound_enabled(&self) -> Result<bool> {
        Ok(self
            .db
            .query_row("SELECT sound_enabled FROM settings WHERE id=1", [], |row| {
                row.get(0)
            })?)
    }

    pub fn set_sound_enabled(&self, enabled: bool) -> Result<()> {
        self.db
            .execute("UPDATE settings SET sound_enabled=?1 WHERE id=1", [enabled])?;
        Ok(())
    }

    pub fn volume(&self) -> Result<f64> {
        Ok(self
            .db
            .query_row("SELECT volume FROM settings WHERE id=1", [], |row| {
                row.get(0)
            })?)
    }

    pub fn filters(&self) -> Result<ReviewFilters> {
        Ok(self.db.query_row(
            "SELECT kind,minimum,maximum,duplicates_only FROM settings WHERE id=1",
            [],
            |row| {
                let kind = match row.get::<_, Option<i64>>(0)? {
                    Some(0) => Some(MediaKind::Image),
                    Some(1) => Some(MediaKind::Video),
                    None => None,
                    Some(value) => return Err(rusqlite::Error::IntegralValueOutOfRange(0, value)),
                };
                Ok(ReviewFilters {
                    kind,
                    minimum: row.get(1)?,
                    maximum: row.get(2)?,
                    duplicates_only: row.get(3)?,
                })
            },
        )?)
    }

    pub fn set_filters(&self, filters: ReviewFilters) -> Result<()> {
        self.db.execute(
            "UPDATE settings SET kind=?1,minimum=?2,maximum=?3,duplicates_only=?4 WHERE id=1",
            params![
                filters.kind.map(|kind| kind as i64),
                filters.minimum,
                filters.maximum,
                filters.duplicates_only,
            ],
        )?;
        Ok(())
    }

    pub fn save_session(
        &self,
        tab: &str,
        current: Option<Token>,
        pass: Option<i64>,
        seconds: Option<f64>,
        volume: Option<f64>,
    ) -> Result<()> {
        self.db.execute(
            "UPDATE settings SET tab=?1,current_file=?2,current_revision=?3,
             skip_limit=?4,playhead=?5,volume=coalesce(?6,volume) WHERE id=1",
            params![
                tab,
                current.map(|t| t.id),
                current.map(|t| t.revision),
                pass,
                seconds,
                volume
            ],
        )?;
        Ok(())
    }

    pub fn saved_tab(&self) -> Result<Option<String>> {
        Ok(self
            .db
            .query_row("SELECT tab FROM settings WHERE id=1", [], |row| row.get(0))?)
    }

    /// Validate one pending preview before the scan reaches its folder.
    /// A saved position never grants access to an unchecked source.
    pub fn resume_point(&self, sources: &[Source]) -> Result<Option<ResumePoint>> {
        let point = self
            .db
            .query_row(
                "SELECT f.path,f.relative,f.volume,f.reliable,f.object,f.size,f.modified,
                f.created,f.changed,f.links,f.id,f.revision,f.mark,s.skip_limit,s.playhead
             FROM settings s JOIN visible_files f
             ON f.id=s.current_file AND f.revision=s.current_revision
             WHERE s.id=1 AND (f.mark=0 OR f.mark BETWEEN 1 AND s.skip_limit)",
                [],
                |row| {
                    Ok(ResumePoint {
                        item: indexed_file(row)?,
                        pass: row.get(13)?,
                        seconds: row.get(14)?,
                    })
                },
            )
            .optional()?;
        let Some(point) = point else { return Ok(None) };
        let file = &point.item.file;
        if !file.can_resume_exact_match()
            || !scan::can_pin(&file.path, sources, scan::Purpose::Preview)
            || !Observation::read(&file.path).is_ok_and(|now| now == *file)
            || scan::is_apple_double(file)
        {
            return Ok(None);
        }
        super::admit(&self.db, point.item.token.id, &file.path)?;
        Ok(self.matches_filters(point.item.token.id)?.then_some(point))
    }

    pub fn in_selection(&self, id: i64) -> Result<bool> {
        Ok(self
            .db
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM eligible WHERE id=?1)")?
            .query_row([id], |row| row.get(0))?)
    }

    pub fn matches_filters(&self, id: i64) -> Result<bool> {
        Ok(self
            .db
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM review_queue WHERE id=?1)")?
            .query_row([id], |row| row.get(0))?)
    }

    pub fn details(&self, item: Token) -> Result<String> {
        let (size, modified): (u64, Option<String>) = self.db.query_row(
            "SELECT size,strftime('%Y-%m-%d %H:%M',modified/1000000000.0,'unixepoch','localtime')
            FROM files WHERE id=?1",
            [item.id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let amount = format_size(size);
        Ok(match modified {
            Some(date) => format!("{amount}   ·   Modified {date}"),
            None => amount,
        })
    }

    /// Include saved observations on unchecked or disconnected drives.
    /// Removed folders retain their data outside this total.
    pub fn library_progress(&self) -> Result<LibraryProgress> {
        Ok(self.db.query_row(
            "SELECT COUNT(*),COUNT(*) FILTER (WHERE mark<0),
             COUNT(*) FILTER (WHERE mark>0),COALESCE(SUM(size),0),
             COALESCE(SUM(size) FILTER (WHERE mark>=0),0) FROM visible_files",
            [],
            |row| {
                Ok(LibraryProgress {
                    total: row.get(0)?,
                    treated: row.get(1)?,
                    skipped: row.get(2)?,
                    total_bytes: row.get(3)?,
                    remaining_bytes: row.get(4)?,
                })
            },
        )?)
    }

    pub fn counts(&self) -> Result<Counts> {
        // PERF: Include the partial index predicate for saved marks.
        Ok(self.db.query_row(
            "SELECT
                COUNT(*),
                (SELECT COUNT(*) FROM review_queue WHERE mark>0),
                (SELECT COUNT(*) FROM visible_files WHERE mark=-1 AND mark<0),
                (SELECT COUNT(*) FROM visible_files WHERE mark=-2 AND mark<0),
                COALESCE(SUM(size),0) FROM review_queue WHERE mark=0",
            [],
            |row| {
                Ok(Counts {
                    remaining: row.get(0)?,
                    skipped: row.get(1)?,
                    kept: row.get(2)?,
                    rejected: row.get(3)?,
                    remaining_bytes: row.get(4)?,
                })
            },
        )?)
    }

    /// Rank only pending files. Browsing history also contains
    /// decisions and explicit copies outside the filtered queue.
    pub fn queue_position(
        &self,
        item: Token,
        sort: Sort,
        pass: Option<i64>,
        fresh: usize,
    ) -> Result<Option<usize>> {
        if !self.matches_filters(item.id)? {
            return Ok(None);
        }
        match item.mark {
            Mark::Fresh => {
                let Some(key) = self.order_key(sort, item.id)? else {
                    return Ok(None);
                };
                let sql = format!(
                    "SELECT 1+COUNT(*) FROM review_queue
                     WHERE mark=0 AND ({}) < ({})",
                    sort.key(),
                    sort.placeholders(),
                );
                Ok(Some(
                    self.db
                        .prepare_cached(&sql)?
                        .query_row(params_from_iter(key), |row| row.get(0))?,
                ))
            }
            Mark::Skipped(sequence) if pass.is_some_and(|limit| sequence <= limit) => {
                // Newly discovered undecided files precede the pass.
                Ok(Some(fresh + self.pass_remaining(sequence)?.0))
            }
            _ => Ok(None),
        }
    }

    /// The Skipped tab includes files outside the filtered queue.
    pub fn saved_skips(&self) -> Result<usize> {
        Ok(self.db.query_row(
            "SELECT COUNT(*) FROM visible_files WHERE mark>0",
            [],
            |row| row.get(0),
        )?)
    }

    /// Include every page of the saved tab, even on offline drives.
    pub fn saved_bytes(&self, decision: Decision) -> Result<u64> {
        let (filter, _) = saved_query(decision);
        Ok(self.db.query_row(
            &format!("SELECT COALESCE(SUM(size),0) FROM visible_files f WHERE {filter}"),
            [],
            |row| row.get(0),
        )?)
    }

    /// Stream every page in display order, independent of selection.
    pub fn export_paths(&self, decision: Decision, output: &mut impl Write) -> Result<()> {
        let query = if decision == Decision::Delete {
            "SELECT path FROM rejections ORDER BY volume,parent,path,id".to_owned()
        } else {
            let (filter, order) = saved_query(decision);
            format!("SELECT f.path FROM visible_files f WHERE {filter} ORDER BY {order}")
        };
        let mut statement = self.db.prepare(&query)?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            write_path(output, &decode(row.get(0)?))?;
        }
        Ok(())
    }

    /// Export exact matches without applying Review filters or marks.
    pub fn export_duplicates(&self, mode: DuplicateExport, output: &mut impl Write) -> Result<()> {
        // PERF: Walk the digest index and sort just one group of
        // native paths at a time. Both peers must still be visible.
        let mut statement = self.db.prepare(
            "SELECT d.size,d.digest,f.path FROM duplicates d
             JOIN files f ON f.id=d.id ORDER BY d.size,d.digest",
        )?;
        let mut rows = statement.query([])?;
        let mut previous = None;
        let mut paths = Vec::new();
        while let Some(row) = rows.next()? {
            let key = (row.get::<_, u64>(0)?, row.get::<_, [u8; 32]>(1)?);
            if previous.is_some_and(|group| group != key) {
                write_duplicate_group(output, mode, &mut paths)?;
                paths.clear();
            }
            previous = Some(key);
            paths.push(decode(row.get(2)?));
        }
        write_duplicate_group(output, mode, &mut paths)
    }

    pub fn saved(&self, decision: Decision, offset: usize, limit: usize) -> Result<Vec<Saved>> {
        let (filter, order) = saved_query(decision);
        let mut query = self.db.prepare(&format!(
            "SELECT f.path,f.relative,f.volume,f.reliable,f.object,f.size,f.modified,
            f.created,f.changed,f.links,f.id,f.revision,f.mark,e.id IS NOT NULL,
            EXISTS(SELECT 1 FROM saved_selection WHERE id=f.id AND revision=f.revision
                   AND path=f.path AND mark=f.mark)
            FROM visible_files f LEFT JOIN eligible e ON e.id=f.id
            WHERE {filter} ORDER BY {order} LIMIT ?1 OFFSET ?2"
        ))?;
        let rows = query.query_map(params![limit, offset], |row| {
            let item = indexed_file(row)?;
            Ok(Saved {
                token: item.token,
                file: item.file,
                available: row.get(13)?,
                selected: row.get(14)?,
                rejection: None,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn saved_selected(&self) -> Result<usize> {
        Ok(self
            .db
            .query_row("SELECT COUNT(*) FROM saved_selection", [], |row| row.get(0))?)
    }

    pub fn select_saved_file(&self, item: Token, path: &Path, selected: bool) -> Result<()> {
        let query = if selected {
            "INSERT OR IGNORE INTO saved_selection(id,revision,path,mark)
             SELECT id,revision,path,mark FROM visible_files
             WHERE id=?1 AND revision=?2 AND path=?3 AND mark=?4 AND (mark=-1 OR mark>0)"
        } else {
            "DELETE FROM saved_selection WHERE id=?1 AND revision=?2 AND path=?3 AND mark=?4"
        };
        self.db.execute(
            query,
            params![item.id, item.revision, encode(path), item.mark.value()],
        )?;
        Ok(())
    }

    pub fn select_only_saved_file(&mut self, item: Token, path: &Path) -> Result<()> {
        let tx = self.db.transaction()?;
        let matched = tx.execute(
            "INSERT OR REPLACE INTO saved_selection(id,revision,path,mark)
             SELECT id,revision,path,mark FROM visible_files
             WHERE id=?1 AND revision=?2 AND path=?3 AND mark=?4 AND (mark=-1 OR mark>0)",
            params![item.id, item.revision, encode(path), item.mark.value()],
        )?;
        if matched != 1 {
            return Err("The list of saved files changed.".into());
        }
        tx.execute("DELETE FROM saved_selection WHERE id<>?1", [item.id])?;
        tx.commit()?;
        Ok(())
    }

    pub fn select_kept_folder(&self, volume: &str, folder: &Path) -> Result<()> {
        // A trailing separator keeps a sibling like `Trip 2` out of
        // `Trip`, even when the path is not representable in UTF-8.
        self.db.execute(
            "INSERT OR IGNORE INTO saved_selection(id,revision,path,mark)
             SELECT id,revision,path,mark FROM visible_files
             WHERE mark<0 AND mark=-1 AND volume=?1 AND substr(path,1,length(?2))=?2",
            params![volume, encode(&folder.join(""))],
        )?;
        Ok(())
    }

    pub fn clear_saved_selection(&self) -> Result<()> {
        self.db.execute("DELETE FROM saved_selection", [])?;
        Ok(())
    }

    pub fn reset_selection(&mut self, expected: usize) -> Result<()> {
        if expected == 0 || self.saved_selected()? != expected {
            return Err("The selection changed. Refresh to try again.".into());
        }
        let tx = self.db.transaction()?;
        reset_selected_rows(&tx, expected)?;
        tx.commit()?;
        Ok(())
    }

    /// The upper bound keeps new skips out of the pass in progress.
    pub fn skip_limit(&self) -> Result<Option<i64>> {
        Ok(self.db.query_row(
            "SELECT MAX(mark) FROM review_queue WHERE mark>0",
            [],
            |row| row.get(0),
        )?)
    }

    pub fn pass_remaining(&self, limit: i64) -> Result<(usize, u64)> {
        Ok(self.db.query_row(
            "SELECT COUNT(*),COALESCE(SUM(size),0) FROM review_queue WHERE mark>0 AND mark<=?1",
            [limit],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?)
    }

    pub fn next_candidate(
        &self,
        sort: Sort,
        pass: Option<i64>,
        unvisited: bool,
    ) -> Result<Option<Token>> {
        // PERF: Separate queries keep each order on its partial index.
        let mut id = self
            .db
            .prepare_cached(&sort.next_fresh())?
            .query_row([unvisited], |row| row.get(0))
            .optional()?;
        if id.is_none()
            && let Some(limit) = pass
        {
            id = self
                .db
                .query_row(NEXT_SKIPPED, params![limit, unvisited], |row| row.get(0))
                .optional()?;
        }
        match id {
            Some(id) => self.current(id),
            None => Ok(None),
        }
    }

    /// Pick one offset in the filtered queue. Never mix skips into
    /// the draw while the current file is the only fresh candidate.
    pub fn random_candidate(
        &self,
        current: Option<Token>,
        pass: Option<i64>,
    ) -> Result<Option<Token>> {
        let fresh: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM review_queue WHERE mark=0)",
            [],
            |row| row.get(0),
        )?;
        let filter = if fresh {
            "mark=0"
        } else {
            "mark>0 AND mark<=?2"
        };
        // PERF: Draw a single offset without sorting by a random
        // value for every row or loading any intervening paths.
        let query = format!(
            "SELECT id FROM review_queue WHERE {filter} AND id IS NOT ?1
             LIMIT 1 OFFSET (SELECT abs(random() % MAX(1,COUNT(*)))
             FROM review_queue WHERE {filter} AND id IS NOT ?1)"
        );
        let mut query = self.db.prepare_cached(&query)?;
        let current = current.map(|token| token.id);
        let id = if fresh {
            query.query_row([current], |row| row.get(0)).optional()?
        } else {
            query
                .query_row(params![current, pass.unwrap_or(i64::MAX)], |row| row.get(0))
                .optional()?
        };
        match id {
            Some(id) => self.current(id),
            None => Ok(None),
        }
    }

    /// A jump into skipped files can leave unvisited predecessors.
    pub fn previous_skip(&self, item: Token) -> Result<Option<Token>> {
        let Mark::Skipped(sequence) = item.mark else {
            return Ok(None);
        };
        let id = self
            .db
            .query_row(
                "SELECT id FROM review_queue WHERE mark>0 AND mark<?1 ORDER BY mark DESC LIMIT 1",
                [sequence],
                |row| row.get(0),
            )
            .optional()?;
        match id {
            Some(id) => self.current(id),
            None => Ok(None),
        }
    }

    /// Use the outgoing skip number even when a re-skip moved the
    /// file beyond this pass. New arrivals always precede skips.
    pub fn pending_after(
        &self,
        item: Token,
        sort: Sort,
        pass: Option<i64>,
    ) -> Result<Option<Token>> {
        let id = if let (Mark::Skipped(sequence), Some(limit)) = (item.mark, pass) {
            self.db
                .query_row(
                    "SELECT id FROM review_queue WHERE mark>0 AND mark>?1 AND mark<=?2
                     AND NOT EXISTS (SELECT 1 FROM review_queue WHERE mark=0)
                     ORDER BY mark LIMIT 1",
                    params![sequence, limit],
                    |row| row.get(0),
                )
                .optional()?
        } else {
            return self.neighbor(sort, item.id, Neighbor::Pending);
        };
        match id {
            Some(id) => self.current(id),
            None => Ok(None),
        }
    }

    pub fn browse(&self, sort: Sort, id: i64, forward: bool) -> Result<Option<Token>> {
        let direction = if forward {
            Neighbor::Next
        } else {
            Neighbor::Previous
        };
        self.neighbor(sort, id, direction)
    }

    fn neighbor(&self, sort: Sort, id: i64, direction: Neighbor) -> Result<Option<Token>> {
        let Some(key) = self.order_key(sort, id)? else {
            return Ok(None);
        };
        let next = self
            .db
            .prepare_cached(&sort.neighbor(direction))?
            .query_row(params_from_iter(key), |row| row.get(0))
            .optional()?;
        match next {
            Some(id) => self.current(id),
            None => Ok(None),
        }
    }

    fn order_key(&self, sort: Sort, id: i64) -> Result<Option<Vec<Value>>> {
        // PERF: Bind each component. A tuple subquery only seeks
        // the first column, which for dates is just a missing flag.
        let sql = format!("SELECT {} FROM eligible WHERE id=?1", sort.key());
        Ok(self
            .db
            .prepare_cached(&sql)?
            .query_row([id], |row| {
                (0..row.as_ref().column_count())
                    .map(|i| row.get(i))
                    .collect::<rusqlite::Result<Vec<Value>>>()
            })
            .optional()?)
    }

    pub fn current(&self, id: i64) -> Result<Option<Token>> {
        Ok(self
            .db
            .query_row(
                "SELECT f.id,f.revision,f.mark FROM actionable f WHERE f.id=?1",
                [id],
                token,
            )
            .optional()?)
    }

    pub fn visit(&self, item: Token) -> Result<()> {
        self.db.execute(
            "INSERT OR REPLACE INTO seen(id,revision) VALUES(?1,?2)",
            params![item.id, item.revision],
        )?;
        self.db.execute(
            "UPDATE eligible SET visited=1,seen=1 WHERE id=?1",
            [item.id],
        )?;
        Ok(())
    }

    pub fn begin_pass(&self) -> Result<()> {
        // Clearing filters can bring undecided files into this pass.
        // Their visits belong to the same previous pass as the skips.
        self.db.execute(
            "UPDATE eligible SET visited=0 WHERE visited AND mark>=0",
            [],
        )?;
        Ok(())
    }

    pub fn decide(&mut self, item: Token, decision: Decision) -> Result<()> {
        if self.verify(item)?.is_none() {
            return Err("File changed or unavailable. Refresh to review it again.".into());
        }
        self.change(item, Some(decision))
    }

    /// Take the checked selection before applying Review filters.
    pub fn prepare_folder(
        &self,
        origin: Token,
        decision: Decision,
        recursive: bool,
    ) -> Result<PreparedFolder> {
        let current = self
            .verify(origin)?
            .ok_or("The current file changed. Refresh to try again.")?;
        if !self.in_selection(origin.id)? {
            return Err("Choose a file in a checked folder.".into());
        }
        let folder = current
            .path
            .parent()
            .ok_or("The file has no parent folder.")?;
        // A trailing separator keeps siblings out of recursive matches.
        // Record the origin last so Undo returns to it when possible.
        let mut query = self.db.prepare(
            "SELECT f.id,f.revision,f.mark,f.size FROM eligible e
             JOIN visible_files f ON f.id=e.id
             WHERE f.volume=?1 AND f.mark>=0
             AND substr(f.path,1,length(?2))=?2 AND (?3 OR f.parent_bytes=?4)
             ORDER BY f.id=?5,f.mark,f.path,f.id",
        )?;
        let mut rows = query.query(params![
            current.volume,
            encode(&folder.join("")),
            recursive,
            encode(folder).len(),
            origin.id
        ])?;
        let mut files = Vec::new();
        let mut bytes = 0;
        while let Some(row) = rows.next()? {
            files.push(token(row)?);
            bytes += row.get::<_, u64>(3)?;
        }
        Ok(PreparedFolder {
            origin,
            decision,
            folder: folder.to_path_buf(),
            recursive,
            files,
            bytes,
        })
    }

    /// Apply only the exact pending files shown in the confirmation.
    pub fn decide_folder(&mut self, prepared: &PreparedFolder) -> Result<()> {
        let current =
            self.prepare_folder(prepared.origin, prepared.decision, prepared.recursive)?;
        if current.files.is_empty() || current != *prepared {
            return Err("The folder contents changed. Check the folder again.".into());
        }
        for &item in &prepared.files {
            if self.verify(item)?.is_none() {
                return Err("A file changed or is unavailable. Refresh before deciding.".into());
            }
        }
        let tx = self.db.transaction()?;
        // Only this transaction can append to the history. Group the
        // new rows without changing how individual skips are numbered.
        let previous: i64 = tx.query_row("SELECT coalesce(max(id),0) FROM actions", [], |row| {
            row.get(0)
        })?;
        for &item in &prepared.files {
            record_change(&tx, item, Some(prepared.decision))?;
        }
        tx.execute(
            "UPDATE actions SET folder_batch=(SELECT max(id) FROM actions) WHERE id>?1",
            [previous],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// A scan can rename a file without changing its revision. Check
    /// the saved path as well, even when the drive is offline.
    pub fn reset(&mut self, item: Token, path: &Path) -> Result<()> {
        let matches: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM visible_files WHERE id=?1 AND path=?2)",
            params![item.id, encode(path)],
            |row| row.get(0),
        )?;
        if !matches {
            return Err("The saved path changed. Refresh to try again.".into());
        }
        self.change(item, None)
    }

    /// Mark the confirmed group atomically. Undo restores one
    /// decision at a time.
    pub fn decide_copies(
        &mut self,
        action: CopyAction,
        origin: Token,
        peers: &[Token],
    ) -> Result<()> {
        let tx = self.db.transaction()?;
        let current = match action {
            CopyAction::KeepCurrent => {
                record_change(&tx, origin, Some(Decision::Keep))?;
                None
            }
            CopyAction::DeleteAll => Some(origin),
        };
        for peer in current.into_iter().chain(peers.iter().copied()) {
            if !matches!(peer.mark, Mark::Fresh | Mark::Skipped(_)) {
                return Err("A copy already has a final decision.".into());
            }
            record_change(&tx, peer, Some(Decision::Delete))?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(super) fn change(&mut self, item: Token, decision: Option<Decision>) -> Result<()> {
        let tx = self.db.transaction()?;
        record_change(&tx, item, decision)?;
        tx.commit()?;
        Ok(())
    }

    pub fn undo_target(&self) -> Result<Option<Token>> {
        Ok(self.undo_action()?.map(|(item, _)| item))
    }

    pub fn undo(&mut self, item: Token) -> Result<Token> {
        let unavailable = "A reviewed file changed or is unavailable. Refresh to continue.";
        let (target, id) = self.undo_action()?.ok_or(unavailable)?;
        if target != item {
            return Err(unavailable.into());
        }
        let mut query = self.db.prepare(
            "SELECT file,revision,after_mark,before_mark FROM actions
             WHERE id=?1 OR folder_batch=?1 ORDER BY id DESC",
        )?;
        let changes = query
            .query_map([id], |row| Ok((token(row)?, Mark::read(row.get(3)?)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(query);
        for &(file, _) in &changes {
            if self.verify(file)?.is_none() {
                return Err(unavailable.into());
            }
        }
        let tx = self.db.transaction()?;
        for &(file, previous) in &changes {
            write_mark(&tx, file, previous)?;
        }
        tx.execute("DELETE FROM actions WHERE id=?1 OR folder_batch=?1", [id])?;
        tx.commit()?;
        Ok(Token {
            mark: changes[0].1,
            ..item
        })
    }

    fn undo_action(&self) -> Result<Option<(Token, i64)>> {
        // Offer a batch only as a whole. A missing member must not
        // leave its peers as separate actions or block older history.
        Ok(self
            .db
            .query_row(
                "SELECT f.id,f.revision,f.mark,a.id FROM actions a
             JOIN actionable f ON f.id=a.file AND f.revision=a.revision
             AND f.mark=a.after_mark
             WHERE a.folder_batch IS NULL OR (a.folder_batch=a.id AND NOT EXISTS (
                 SELECT 1 FROM actions m WHERE m.folder_batch=a.id AND NOT EXISTS (
                     SELECT 1 FROM actionable p WHERE p.id=m.file
                     AND p.revision=m.revision AND p.mark=m.after_mark
                 )
             )) ORDER BY a.id DESC LIMIT 1",
                [],
                |row| Ok((token(row)?, row.get(3)?)),
            )
            .optional()?)
    }
}

pub fn format_size(size: u64) -> String {
    if size < 1000 {
        return format!("{size} B");
    }
    let (unit, label) = match size {
        0..1_000_000 => (1_000, "KB"),
        1_000_000..1_000_000_000 => (1_000_000, "MB"),
        1_000_000_000..1_000_000_000_000 => (1_000_000_000, "GB"),
        _ => (1_000_000_000_000, "TB"),
    };
    format!("{}.{} {label}", size / unit, (size % unit) / (unit / 10))
}

impl Sort {
    pub(super) fn next_fresh(self) -> String {
        let order = self.key();
        format!(
            "SELECT id FROM review_queue WHERE mark=0 AND (NOT ?1 OR visited=0)
            ORDER BY {order} LIMIT 1"
        )
    }

    pub(super) fn neighbor(self, direction: Neighbor) -> String {
        let key = self.key();
        let values = self.placeholders();
        let (filter, comparison, order) = match direction {
            Neighbor::Pending => ("mark=0", ">", key.to_owned()),
            Neighbor::Next => ("mark=0 OR seen", ">", key.to_owned()),
            Neighbor::Previous => (
                "mark=0 OR seen",
                "<",
                format!("{} DESC", key.replace(',', " DESC,")),
            ),
        };
        format!(
            "SELECT id FROM review_queue WHERE ({filter}) AND ({key}) {comparison} ({values})
             ORDER BY {order} LIMIT 1"
        )
    }

    const fn placeholders(self) -> &'static str {
        match self {
            Self::Newest => "?,?,?",
            Self::Largest | Self::Path => "?,?",
        }
    }

    const fn key(self) -> &'static str {
        match self {
            Self::Largest => "size_order,id",
            Self::Newest => "undated,date_order,id",
            Self::Path => "path,id",
        }
    }
}

pub(super) const NEXT_SKIPPED: &str = "SELECT id FROM review_queue WHERE mark>0 AND mark<=?1
    AND (NOT ?2 OR visited=0) ORDER BY mark LIMIT 1";

pub(super) fn reset_selected_rows(tx: &Connection, expected: usize) -> Result<()> {
    // A rename can preserve the revision. Validate each original
    // path while recording one undo action per returned file.
    let matched = tx.execute(
        "INSERT INTO actions(file,revision,before_mark,after_mark)
         SELECT f.id,f.revision,f.mark,0 FROM saved_selection s
         CROSS JOIN visible_files f ON f.id=s.id AND f.revision=s.revision
         AND f.path=s.path AND f.mark=s.mark ORDER BY s.id",
        [],
    )?;
    if matched != expected {
        return Err("The selection changed. Refresh to try again.".into());
    }
    tx.execute_batch(
        "UPDATE files SET mark=0 WHERE id IN (SELECT id FROM saved_selection);
         UPDATE eligible SET mark=0,visited=0 WHERE id IN (SELECT id FROM saved_selection);
         DELETE FROM saved_selection;",
    )?;
    Ok(())
}

fn write_duplicate_group(
    output: &mut impl Write,
    mode: DuplicateExport,
    paths: &mut [PathBuf],
) -> Result<()> {
    paths.sort_unstable_by(|a, b| natural_path_order(a, b));
    let omit = match mode {
        DuplicateExport::All => None,
        DuplicateExport::OmitFirst => Some(0),
        // The first minimum breaks ties in natural path order.
        DuplicateExport::OmitShallowest => {
            (0..paths.len()).min_by_key(|&i| paths[i].components().count())
        }
    };
    for (index, path) in paths.iter().enumerate() {
        if Some(index) != omit {
            write_path(output, path)?;
        }
    }
    Ok(())
}

/// Compare full paths in natural order, so `roll2/9` comes before
/// `roll2/10` and both come before `roll10/1`.
fn natural_path_order(left: &Path, right: &Path) -> Ordering {
    let mut left = left.as_os_str().as_encoded_bytes();
    let mut right = right.as_os_str().as_encoded_bytes();
    while let ([a, rest_a @ ..], [b, rest_b @ ..]) = (left, right) {
        let order = if a.is_ascii_digit() && b.is_ascii_digit() {
            take_number(&mut left).cmp(&take_number(&mut right))
        } else {
            left = rest_a;
            right = rest_b;
            a.cmp(b)
        };
        if order != Ordering::Equal {
            return order;
        }
    }
    left.len().cmp(&right.len())
}

/// Compare numbers without parsing or overflowing. Significant
/// length comes first, then digits, then fewer leading zeros.
fn take_number<'a>(input: &mut &'a [u8]) -> (usize, &'a [u8], usize) {
    let length = input
        .iter()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    let (digits, rest) = input.split_at(length);
    *input = rest;
    let zeros = digits.iter().take_while(|&&byte| byte == b'0').count();
    let value = &digits[zeros..];
    (value.len(), value, length)
}

fn write_path(output: &mut impl Write, path: &Path) -> Result<()> {
    let line = path
        .to_str()
        .ok_or("Cannot export a path that isn’t valid UTF-8.")?;
    if line.contains(['\n', '\r']) {
        return Err("Cannot export a path containing a line break.".into());
    }
    writeln!(output, "{line}")?;
    Ok(())
}

// PERF: Use the same partial index predicates for pages and totals.
fn saved_query(decision: Decision) -> (&'static str, &'static str) {
    let grouped = "f.volume,substr(f.path,1,f.parent_bytes),f.path,f.id";
    match decision {
        Decision::Keep => ("f.mark=-1", grouped),
        Decision::Delete => ("f.mark<0 AND f.mark=-2", "f.path,f.id"),
        Decision::Skip => ("f.mark>0", grouped),
    }
}

fn record_change(tx: &Connection, item: Token, decision: Option<Decision>) -> Result<()> {
    if item.decision() == decision && decision != Some(Decision::Skip) {
        return Ok(());
    }
    tx.execute(
        "INSERT INTO actions(file,revision,before_mark,after_mark)
            VALUES(?1,?2,?3,0)",
        params![item.id, item.revision, item.mark.value()],
    )?;
    let sequence = tx.last_insert_rowid();
    // A user decision, even if later undone, takes priority over
    // evidence still being hashed for a possible move.
    tx.execute(
        "UPDATE move_candidates SET decided=1 WHERE file=?1 AND NOT original",
        [item.id],
    )?;
    let mark = match decision {
        Some(Decision::Keep) => Mark::Kept,
        Some(Decision::Delete) => Mark::Rejected,
        Some(Decision::Skip) => Mark::Skipped(sequence),
        None => Mark::Fresh,
    };
    tx.execute(
        "UPDATE actions SET after_mark=?1 WHERE id=?2",
        params![mark.value(), sequence],
    )?;
    write_mark(tx, item, mark)?;
    if item.mark == Mark::Rejected && decision.is_none() {
        tx.execute("DELETE FROM rejections WHERE id=?1", [item.id])?;
    }
    if matches!(item.mark, Mark::Kept | Mark::Skipped(_)) {
        tx.execute("DELETE FROM saved_selection WHERE id=?1", [item.id])?;
    }
    Ok(())
}

pub(super) fn write_mark(db: &Connection, item: Token, mark: Mark) -> Result<()> {
    let updated = db.execute(
        "UPDATE files SET mark=?1 WHERE id=?2 AND revision=?3
        AND mark=?4 AND missing=0",
        params![mark.value(), item.id, item.revision, item.mark.value()],
    )?;
    if updated != 1 {
        return Err("This entry changed. Refresh before deciding.".into());
    }
    if item.mark == Mark::Rejected {
        db.execute("DELETE FROM trash_attempts WHERE file=?1", [item.id])?;
    }
    db.execute(
        "UPDATE eligible SET mark=?1,visited=0 WHERE id=?2",
        params![mark.value(), item.id],
    )?;
    Ok(())
}

fn token(row: &Row<'_>) -> rusqlite::Result<Token> {
    Ok(Token {
        id: row.get(0)?,
        revision: row.get(1)?,
        mark: Mark::read(row.get(2)?)?,
    })
}

impl Mark {
    // Positive values are action IDs. A single column makes a skip
    // and a final decision mutually exclusive.
    pub(super) const fn value(self) -> i64 {
        match self {
            Self::Fresh => 0,
            Self::Kept => -1,
            Self::Rejected => -2,
            Self::Skipped(id) => id,
        }
    }

    pub(super) fn read(value: i64) -> rusqlite::Result<Self> {
        match value {
            0 => Ok(Self::Fresh),
            -1 => Ok(Self::Kept),
            -2 => Ok(Self::Rejected),
            1.. => Ok(Self::Skipped(value)),
            _ => Err(rusqlite::Error::IntegralValueOutOfRange(2, value)),
        }
    }
}
