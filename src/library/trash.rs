//! Inspect rejected files and move only the confirmed selection.

use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::thread;
use std::time::Duration;

use super::{Inspection, PAGE_SIZE, Page, TrashReport, Worker};
use crate::catalog::{CheckFailure, IndexedFile, Result, Selection, Token, Totals, Warnings};
use crate::scan;

pub(super) struct Check {
    direct: bool,
    retained: Option<(i64, Warnings)>,
    batches: SyncSender<Vec<IndexedFile>>,
    results: Receiver<(i64, Option<CheckFailure>, bool)>,
}

pub(super) struct Verifier {
    sources: Vec<scan::Source>,
    requests: Receiver<Vec<IndexedFile>>,
    send: SyncSender<(i64, Option<CheckFailure>, bool)>,
}

impl Worker {
    pub(super) fn leave_rejections(&mut self) -> Result<()> {
        self.check = None;
        self.state.inspection = None;
        self.state.selection = Totals::default();
        self.state.trash_report = None;
        self.catalog.clear_rejections()
    }

    pub(super) fn update_rejections(&mut self) -> Result<()> {
        if self.check.is_some() || matches!(self.state.inspection, Some(Inspection::Moving { .. }))
        {
            return Ok(());
        }
        let totals = self.catalog.rejection_totals()?;
        self.state.selection = totals;
        let count = match self.state.inspection {
            Some(Inspection::Ready { warnings, .. }) => totals.selected + warnings.excluded,
            _ => totals.count,
        };
        self.state.offset = self
            .state
            .offset
            .min(count.saturating_sub(1) / PAGE_SIZE * PAGE_SIZE);
        self.state.rows = self.catalog.rejections(
            self.state.offset,
            PAGE_SIZE,
            self.state.inspection.is_some(),
        )?;
        self.state.has_more = self.state.offset + PAGE_SIZE < count;
        Ok(())
    }

    pub(super) fn return_to_review(&mut self, token: Token, path: &Path) -> Result<()> {
        if !matches!(self.state.page, Page::Rejected | Page::Kept | Page::Skipped)
            || !self
                .state
                .rows
                .iter()
                .any(|row| row.token == token && row.file.path == path)
        {
            return Err("The saved file changed. Refresh to try again.".into());
        }
        if self.state.inspection.is_some() {
            self.close_inspection()?;
        }
        self.catalog.reset(token, path)
    }

    pub(super) fn select(&self, target: &Selection, selected: bool) -> Result<()> {
        self.require_selection_page()?;
        if let Selection::File(token, path) | Selection::Folder(token, path) = target
            && !self
                .state
                .rows
                .iter()
                .any(|row| row.token == *token && row.file.path == *path)
        {
            return Err("The list of deleted files changed.".into());
        }
        self.catalog.select_rejections(target, selected)
    }

    pub(super) fn unmark_selected(&mut self) -> Result<()> {
        self.require_selection_page()?;
        self.catalog.unmark_selected(self.state.selection.chosen())
    }

    pub(super) fn inspect(&mut self, direct: bool) -> Result<()> {
        self.require_selection_page()?;
        if direct && !crate::trash::available() {
            return Err("System Trash is unavailable.".into());
        }
        let selection = self.catalog.rejection_totals()?;
        if selection.blocked > 0 {
            return Err("Deselect files ineligible for Trash before inspecting.".into());
        }
        let total = selection.selected;
        if total == 0 {
            return Err("Select files to inspect.".into());
        }
        let sources = self.catalog.sources()?;
        let first = self.catalog.inspection_batch(0, PAGE_SIZE)?;
        if first.is_empty() {
            return Err("Selection changed. Refresh to try again.".into());
        }
        // Each inspection owns its channels. Cancelling drops the
        // receiver, so a delayed drive cannot update a new selection.
        let (batches, requests) = mpsc::sync_channel::<Vec<IndexedFile>>(1);
        let (send, results) = mpsc::sync_channel(1);
        batches.send(first)?;
        let job = Verifier {
            sources,
            requests,
            send,
        };
        if let Some(reader) = &self.verifier {
            reader
                .try_send(job)
                .map_err(|_| "Waiting for a previous file check. Try again shortly.")?;
        } else {
            self.verifier = Some(start_verifier(job));
        }
        self.state.trash_report = None;
        self.check = Some(Check {
            direct,
            retained: None,
            batches,
            results,
        });
        self.state.inspection = Some(Inspection::Checking { checked: 0, total });
        self.return_offset = self.state.offset;
        self.state.offset = 0;
        Ok(())
    }

    pub(super) fn check_step(&mut self) -> Result<bool> {
        let Some(check) = &mut self.check else {
            return Ok(false);
        };
        let (id, issue, last) = match check.results.recv_timeout(Duration::from_millis(10)) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => return Ok(false),
            Err(RecvTimeoutError::Disconnected) => return Err("Inspection stopped.".into()),
        };
        if let Some((group, mut warnings)) = check.retained.take() {
            // One accessible survivor suffices. A failed check leaves
            // the warning in place until another candidate succeeds.
            if issue.is_none() {
                warnings.unverified -= 1;
                self.check_retained(group + 1, 0, warnings)?;
            } else {
                self.check_retained(group, id, warnings)?;
            }
            return Ok(true);
        }
        if let Some(reason) = issue {
            self.catalog.exclude_rejection(id, reason)?;
        }
        let Some(Inspection::Checking { checked, total }) = &mut self.state.inspection else {
            return Err("No inspection in progress.".into());
        };
        *checked += 1;
        if last {
            let next = self.catalog.inspection_batch(id, PAGE_SIZE)?;
            if !next.is_empty() {
                check.batches.send(next)?;
            } else if checked != total {
                self.close_inspection()?;
                self.state.error = Some("Selection changed. Refresh to try again.".into());
            } else {
                self.check_retained(0, 0, self.catalog.inspect_copies()?)?;
            }
        }
        Ok(true)
    }

    fn check_retained(&mut self, group: i64, after: i64, warnings: Warnings) -> Result<()> {
        let check = self.check.as_mut().ok_or("No inspection in progress.")?;
        if warnings.unverified > 0
            && let Some((next, file)) = self.catalog.retained_copy(group, after)?
        {
            check.retained = Some((next, warnings));
            check.batches.send(vec![file])?;
            return Ok(());
        }
        self.inspection_id += 1;
        self.state.inspection = Some(Inspection::Ready {
            id: self.inspection_id,
            warnings,
            direct: check.direct,
        });
        self.check = None;
        Ok(())
    }

    pub(super) fn close_inspection(&mut self) -> Result<()> {
        if self.state.inspection.take().is_some() {
            self.check = None;
            self.state.offset = self.return_offset;
            self.catalog.close_inspection()?;
        }
        Ok(())
    }

    pub(super) fn confirm_trash(&mut self, id: u64) -> Result<()> {
        if !crate::trash::available()
            || self.state.page != Page::Rejected
            || self.state.scanning
            || !matches!(self.state.inspection, Some(Inspection::Ready { id: ready, .. }) if ready == id)
        {
            return Err("Inspect the selection again before moving files.".into());
        }
        let total = self.catalog.rejection_totals()?.selected;
        if total == 0 || total != self.state.selection.selected {
            return Err("Selection changed. Inspect the files again.".into());
        }
        // Drop excluded rows from the selection so each step can
        // take the first remaining file using the selection index.
        self.catalog.close_inspection()?;
        // Consume the confirmation before yielding to the command loop.
        self.state.inspection = Some(Inspection::Moving {
            total,
            moved: 0,
            failed: 0,
        });
        self.hashing.cancel();
        self.state.hashing.active = false;
        Ok(())
    }

    /// Check for Stop or disconnection between files. A catalog
    /// error must stop the worker with its last attempt recoverable.
    pub(super) fn trash_step(
        &mut self,
        move_file: impl FnOnce(&Path) -> io::Result<()>,
    ) -> Result<()> {
        let Some(Inspection::Moving {
            total,
            moved,
            failed,
        }) = &mut self.state.inspection
        else {
            return Err("No confirmed move in progress.".into());
        };
        let sources = self.catalog.sources()?;
        let Some(item) = self.catalog.next_trash()? else {
            self.state.error = Some("Selection changed. Inspect the remaining files again.".into());
            return self.finish_trash();
        };
        match verified_file(&item, &sources) {
            Ok(handle) => {
                // SECURITY: Hold the checked file open, then recheck
                // the name. The OS resolves it separately. A concurrent
                // rename in this narrow gap can trash a replacement
                // file or directory. Recovery depends on OS retention.
                // A file reference could follow a rename or choose a
                // different hard link, losing the reviewed name.
                match item
                    .file
                    .verify_open(&handle)
                    .and_then(|()| move_file(&item.file.path))
                {
                    Ok(()) => {
                        self.catalog.trash_succeeded(&item)?;
                        *moved += 1;
                    }
                    Err(error) => {
                        self.catalog.trash_failed(&item, &error.to_string())?;
                        *failed += 1;
                    }
                }
            }
            Err(issue) => {
                self.catalog.exclude_rejection(item.token.id, issue)?;
                self.catalog.trash_failed(&item, issue.message())?;
                *failed += 1;
            }
        }
        if *moved + *failed == *total {
            self.finish_trash()?;
        }
        Ok(())
    }

    pub(super) fn finish_trash(&mut self) -> Result<()> {
        let Some(Inspection::Moving {
            total,
            moved,
            failed,
        }) = self.state.inspection
        else {
            // Stop can arrive as the last file finishes.
            return Ok(());
        };
        self.close_inspection()?;
        self.catalog.select_rejections(&Selection::All, false)?;
        self.state.trash_report = Some(TrashReport {
            total,
            moved,
            failed,
        });
        if moved > 0 {
            self.copy_review = None;
        }
        self.restart_hashing()
    }

    fn require_selection_page(&self) -> Result<()> {
        if self.state.page != Page::Rejected
            || self.state.scanning
            || self.state.inspection.is_some()
        {
            return Err("Wait for the scan or return to Deleted to change the selection.".into());
        }
        Ok(())
    }
}

// PERF: Use one reader even if a drive is stalled and the reviewer
// cancels and restarts the inspection.
fn start_verifier(first: Verifier) -> SyncSender<Verifier> {
    let (send, jobs) = mpsc::sync_channel::<Verifier>(1);
    thread::spawn(move || {
        'job: for job in std::iter::once(first).chain(jobs) {
            for batch in job.requests {
                let mut files = batch.into_iter().peekable();
                while let Some(item) = files.next() {
                    let issue = verified_file(&item, &job.sources).err();
                    if job
                        .send
                        .send((item.token.id, issue, files.peek().is_none()))
                        .is_err()
                    {
                        continue 'job;
                    }
                }
            }
        }
    });
    send
}

pub(super) fn verified_file(
    item: &IndexedFile,
    sources: &[scan::Source],
) -> std::result::Result<File, CheckFailure> {
    let file = &item.file;
    if !file.reliable
        || scan::in_trash(file)
        || !scan::can_pin(&file.path, sources, scan::Purpose::Trash)
    {
        return Err(CheckFailure::Folder);
    }
    file.open_verified().map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => CheckFailure::Unavailable,
        io::ErrorKind::InvalidData => CheckFailure::Changed,
        _ => CheckFailure::Unreadable,
    })
}
