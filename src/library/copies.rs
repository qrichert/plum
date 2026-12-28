//! Browse matching paths separately from the ordinary selection.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{
    CopyAction, CopyDirection, CopyMarker, CopyPage, CopyRow, PAGE_SIZE, Page, PreparedCopies,
    VisitKind, Worker,
};
use crate::catalog::{CopyGroup, IndexedFile, Result, Token};
use crate::identity::Observation;
use crate::review::Decision;
use crate::scan::{self, Source, Status};

pub(super) struct CopyReview {
    pub(super) group: CopyGroup,
    after: i64,
    through: i64,
}

impl Worker {
    pub(super) fn update_copies(&mut self) -> Result<()> {
        // PERF: Aggregate the whole index only while the totals are
        // visible. Limit recomputation during hashing, then refresh
        // immediately on pause or completion.
        if self.state.page != Page::Folders || self.state.scanning {
            self.state.duplicate_totals = None;
        } else if self.state.duplicate_totals.is_none()
            || !self.state.hashing.active
            || self.last_totals.elapsed() >= Duration::from_secs(3)
        {
            self.state.duplicate_totals = Some(self.catalog.duplicate_totals(None)?);
            self.last_totals = Instant::now();
        }
        let current = self.state.current.as_ref().map(|item| item.token);
        let group = match current {
            Some(token) if self.state.page == Page::Review => self.catalog.copy_group(token)?,
            _ => None,
        };
        // Going back or undoing can leave the group. Forward navigation
        // must then follow the file the reviewer can actually see.
        if self.state.page == Page::Review
            && let Some(review) = &self.copy_review
            && group.is_none_or(|current| !review.group.contains_same_content(current))
        {
            self.copy_review = None;
        }
        self.state.copy_marker = match group {
            Some(group) if self.copy_review.is_some() => {
                CopyMarker::Reviewing(self.catalog.peer_count(group)?)
            }
            Some(group) => CopyMarker::Available(self.catalog.peer_count(group)?),
            None => CopyMarker::None,
        };
        if group.is_none()
            || self
                .state
                .copies
                .as_ref()
                .is_some_and(|page| Some(page.origin) != current)
        {
            self.state.copies = None;
        }
        Ok(())
    }

    pub(super) fn show_copies(&mut self, origin: Token, direction: CopyDirection) -> Result<()> {
        let group = self.visible_group(origin)?;
        let current = self.catalog.lookup(origin)?.ok_or("The preview changed.")?;
        let (after, through) = match direction {
            CopyDirection::First => (0, i64::MAX),
            CopyDirection::Next | CopyDirection::Previous => {
                let page = self
                    .state
                    .copies
                    .as_ref()
                    .filter(|page| page.origin == origin)
                    .ok_or("The list of copies changed.")?;
                if direction == CopyDirection::Next && page.next {
                    (
                        page.rows.last().ok_or("No more copies.")?.token.id,
                        i64::MAX,
                    )
                } else if direction == CopyDirection::Previous && page.previous {
                    (
                        0,
                        page.rows.first().ok_or("No earlier copies.")?.token.id - 1,
                    )
                } else {
                    return Err("The list of copies changed.".into());
                }
            }
        };
        let backwards = direction == CopyDirection::Previous;
        let mut files = self
            .catalog
            .peers(group, after, through, PAGE_SIZE + 1, backwards)?;
        let more = files.len() > PAGE_SIZE;
        files.truncate(PAGE_SIZE);
        if backwards {
            files.reverse();
        }
        let sources = self.catalog.sources()?;
        let mut rows = Vec::with_capacity(files.len());
        for item in files {
            let status = self.copy_status(&item, &sources)?;
            let hard_link = item.file.volume == current.volume
                && current.stamp.object.is_some()
                && item.file.stamp.object == current.stamp.object;
            rows.push(CopyRow {
                token: item.token,
                path: item.file.path,
                status,
                hard_link,
            });
        }
        self.state.copies = Some(CopyPage {
            prepared: None,
            totals: self.catalog.duplicate_totals(Some(group))?,
            origin,
            rows,
            previous: if backwards { more } else { after > 0 },
            next: backwards || more,
        });
        Ok(())
    }

    pub(super) fn prepare_copies(&mut self, origin: Token, action: CopyAction) -> Result<()> {
        let group = self.visible_group(origin)?;
        if self.scan.is_some()
            || self
                .state
                .copies
                .as_ref()
                .is_none_or(|page| page.origin != origin)
        {
            return Err("Open Copies after scanning to choose files.".into());
        }
        let sources = self.catalog.sources()?;
        self.verify_current_copy(origin, action, &sources)?;
        let mut prepared = PreparedCopies {
            action,
            peers: Vec::new(),
            unchanged: 0,
        };
        let mut after = 0;
        // PERF: A group can span many pages. Retain only the exact
        // decision tokens for confirmation, never all file paths.
        loop {
            let peers = self
                .catalog
                .peers(group, after, i64::MAX, PAGE_SIZE, false)?;
            if peers.is_empty() {
                break;
            }
            for item in peers {
                after = item.token.id;
                if self.can_reject_copy(&item, &sources)? {
                    prepared.peers.push(item.token);
                } else {
                    prepared.unchanged += 1;
                }
            }
        }
        if let Some(page) = &mut self.state.copies {
            page.prepared = Some(prepared.into());
        }
        Ok(())
    }

    pub(super) fn confirm_copies(
        &mut self,
        origin: Token,
        prepared: &Arc<PreparedCopies>,
    ) -> Result<()> {
        let group = self.visible_group(origin)?;
        let changed = "The copies changed. Reopen Copies to check them again.";
        // Compare the actual selection behind the displayed count.
        // New matches may have appeared since the popup opened.
        if self.scan.is_some()
            || (prepared.action == CopyAction::KeepCurrent && prepared.peers.is_empty())
            || !self.state.copies.as_ref().is_some_and(|page| {
                page.origin == origin
                    && page
                        .prepared
                        .as_ref()
                        .is_some_and(|set| Arc::ptr_eq(set, prepared))
            })
        {
            return Err(changed.into());
        }
        let sources = self.catalog.sources()?;
        for token in &prepared.peers {
            let item = self
                .catalog
                .peers(group, token.id - 1, token.id, 1, false)?
                .pop()
                .ok_or(changed)?;
            if item.token != *token || !self.can_reject_copy(&item, &sources)? {
                return Err(changed.into());
            }
        }
        self.verify_current_copy(origin, prepared.action, &sources)?;
        self.catalog
            .decide_copies(prepared.action, origin, &prepared.peers)?;
        self.state.copies = None;
        self.state.current = None;
        self.copy_review = None;
        self.continue_after(origin)
    }

    fn can_reject_copy(&self, item: &IndexedFile, sources: &[Source]) -> Result<bool> {
        Ok(matches!(item.token.decision(), None | Some(Decision::Skip))
            && item.file.stamp.links == Some(1)
            && self.can_mark_copy(item, sources)?)
    }

    fn verify_current_copy(
        &self,
        origin: Token,
        action: CopyAction,
        sources: &[Source],
    ) -> Result<()> {
        let file = self
            .catalog
            .lookup(origin)?
            .ok_or("The current file changed.")?;
        let item = IndexedFile {
            token: origin,
            file,
        };
        if action == CopyAction::DeleteAll {
            if self.can_reject_copy(&item, sources)? {
                return Ok(());
            }
            return Err("The current file is protected. Only undecided or skipped files with a verified identity and one link can be deleted together.".into());
        }
        if self.can_mark_copy(&item, sources)? {
            return Ok(());
        }
        Err("Plum can’t verify the file to keep in a checked folder.".into())
    }

    fn can_mark_copy(&self, item: &IndexedFile, sources: &[Source]) -> Result<bool> {
        // An identical replacement on a portable drive could inherit
        // a reversible mark. Physical Trash still needs stable IDs.
        let file = &item.file;
        Ok(file.can_resume_exact_match()
            && self.catalog.in_selection(item.token.id)?
            && !scan::in_trash(file)
            && scan::can_pin(&file.path, sources, scan::Purpose::Preview)
            && file.open_verified().is_ok())
    }

    pub(super) fn reveal_copy(
        &mut self,
        origin: Token,
        token: Token,
        path: &Path,
    ) -> Result<Observation> {
        let group = self.visible_group(origin)?;
        let visible = self.state.copies.as_ref().is_some_and(|page| {
            page.origin == origin
                && page.rows.iter().any(|row| {
                    row.token == token
                        && row.path == path
                        && matches!(row.status, Status::Online | Status::Uncertain)
                })
        });
        if visible
            && let Some(item) = self
                .catalog
                .peers(group, token.id - 1, token.id, 1, false)?
                .pop()
            && item.token == token
            && item.file.path == path
            && matches!(
                self.copy_status(&item, &self.catalog.sources()?)?,
                Status::Online | Status::Uncertain
            )
        {
            return Ok(item.file);
        }
        Err("Copy changed or unavailable. Refresh to try again.".into())
    }

    pub(super) fn start_copies(&mut self, origin: Token) -> Result<()> {
        let group = self.visible_group(origin)?;
        self.copy_review = Some(CopyReview {
            group,
            after: 0,
            through: self.catalog.last_peer(group)?,
        });
        Ok(())
    }

    /// Keep a cursor over the original group even after the reviewer
    /// marks its first item. The next normal candidate stays untouched.
    pub(super) fn advance_copy(&mut self) -> Result<bool> {
        let Some(mut review) = self.copy_review.take() else {
            return Ok(false);
        };
        let sources = self.catalog.sources()?;
        while review.after < review.through {
            let peers =
                self.catalog
                    .peers(review.group, review.after, review.through, PAGE_SIZE, false)?;
            if peers.is_empty() {
                break;
            }
            for item in peers {
                review.after = item.token.id;
                if matches!(
                    item.token.decision(),
                    Some(Decision::Keep | Decision::Delete)
                ) {
                    continue;
                }
                if !matches!(
                    self.copy_status(&item, &sources)?,
                    Status::Online | Status::Uncertain
                ) {
                    continue;
                }
                self.catalog.admit_copy(item.token)?;
                self.present(item.token, &item.file, VisitKind::Copy)?;
                self.copy_review = Some(review);
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn visible_group(&self, origin: Token) -> Result<CopyGroup> {
        if self.state.page == Page::Review
            && let Some(item) = &self.state.current
            && item.token == origin
            && let Some(file) = self.catalog.lookup(origin)?
            && file.path == item.path
            && let Some(group) = self.catalog.copy_group(origin)?
        {
            return Ok(group);
        }
        Err("The current file or its copies changed. Refresh to try again.".into())
    }

    fn copy_status(&mut self, item: &IndexedFile, sources: &[Source]) -> Result<Status> {
        let status = scan::known_status(&item.file, sources);
        if !matches!(status, Status::Online | Status::Uncertain) {
            return Ok(status);
        }
        match Observation::read(&item.file.path) {
            Ok(now) if now == item.file => Ok(status),
            Ok(now) if now.volume != item.file.volume => Ok(Status::WrongVolume),
            Ok(_) => {
                self.catalog.invalidate_fingerprint(item.token)?;
                let progress = &mut self.state.hashing;
                progress.completed = progress.completed.saturating_sub(1);
                progress.completed_bytes = progress
                    .completed_bytes
                    .saturating_sub(item.file.stamp.size);
                self.catalog.block_hash(item.token.id)?;
                self.state.hashing.errors += 1;
                Ok(Status::Replaced)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Status::Offline),
            Err(_) => Ok(Status::Unreadable),
        }
    }
}
