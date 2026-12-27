//! Inspect rejected files without changing decisions or moving files.

use std::io;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::thread;
use std::time::Duration;

use super::{Inspection, PAGE_SIZE, Page, Worker};
use crate::catalog::{CheckFailure, IndexedFile, Result, Selection, Token, Totals};
use crate::scan;

pub(super) struct Check {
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
        self.catalog.clear_rejections()
    }

    pub(super) fn update_rejections(&mut self) -> Result<()> {
        if self.check.is_some() {
            return Ok(());
        }
        let totals = self.catalog.rejection_totals()?;
        self.state.selection = totals;
        let count = match self.state.inspection {
            Some(Inspection::Ready(warnings)) => totals.selected + warnings.excluded,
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
        if !matches!(self.state.page, Page::Rejected | Page::Kept)
            || !self
                .state
                .rows
                .iter()
                .any(|row| row.token == token && row.path == path)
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
                .any(|row| row.token == *token && row.path == *path)
        {
            return Err("The list of rejected files changed.".into());
        }
        self.catalog.select_rejections(target, selected)
    }

    pub(super) fn inspect(&mut self) -> Result<()> {
        self.require_selection_page()?;
        let total = self.catalog.rejection_totals()?.selected;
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
        self.check = Some(Check { batches, results });
        self.state.inspection = Some(Inspection::Checking { checked: 0, total });
        self.return_offset = self.state.offset;
        self.state.offset = 0;
        Ok(())
    }

    pub(super) fn check_step(&mut self) -> Result<bool> {
        let Some(check) = &self.check else {
            return Ok(false);
        };
        let (id, issue, last) = match check.results.recv_timeout(Duration::from_millis(10)) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => return Ok(false),
            Err(RecvTimeoutError::Disconnected) => return Err("Inspection stopped.".into()),
        };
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
                self.state.inspection = Some(Inspection::Ready(self.catalog.inspect_copies()?));
                self.check = None;
            }
        }
        Ok(true)
    }

    pub(super) fn close_inspection(&mut self) -> Result<()> {
        if self.state.inspection.take().is_some() {
            self.check = None;
            self.state.offset = self.return_offset;
            self.catalog.close_inspection()?;
        }
        Ok(())
    }

    fn require_selection_page(&self) -> Result<()> {
        if self.state.page != Page::Rejected
            || self.state.scanning
            || self.state.inspection.is_some()
        {
            return Err("Wait for the scan or return to Rejected to change the selection.".into());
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
                    let issue = verification_issue(&item, &job.sources);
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

fn verification_issue(item: &IndexedFile, sources: &[scan::Source]) -> Option<CheckFailure> {
    if !scan::can_pin(&item.file.path, sources) {
        return Some(CheckFailure::Folder);
    }
    let error = item.file.open_verified().err()?;
    Some(match error.kind() {
        io::ErrorKind::NotFound => CheckFailure::Unavailable,
        io::ErrorKind::InvalidData => CheckFailure::Changed,
        _ => CheckFailure::Unreadable,
    })
}
