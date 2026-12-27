//! Run library commands and background discovery without blocking egui.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;

use crate::Action;
use crate::catalog::{Catalog, Result, Saved, Sort, Token};
use crate::external;
use crate::identity::Observation;
use crate::scan::{self, Batch, Source, Status};

#[cfg(test)]
mod tests;

pub const PAGE_SIZE: usize = 32;

pub struct Library {
    pub state: Snapshot,
    pub busy: bool,
    pub failed: bool,
    commands: Sender<Command>,
    updates: Receiver<(Snapshot, bool)>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Page {
    #[default]
    Folders,
    Review,
    Kept,
    Rejected,
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub page: Page,
    pub sources: Vec<(Source, Option<Status>)>,
    pub sort: Sort,
    pub scanning: bool,
    pub found: usize,
    pub problems: usize,
    pub last_problem: Option<String>,
    pub error: Option<String>,
    pub remaining: usize,
    pub skipped: usize,
    pub kept: usize,
    pub rejected: usize,
    pub rows: Vec<Saved>,
    pub offset: usize,
    pub has_more: bool,
    pub current: Option<Item>,
    pub undo: Option<Token>,
}

#[derive(Clone, Debug)]
pub struct Item {
    pub token: Token,
    pub path: PathBuf,
    pub details: String,
}

pub enum Command {
    Show(Page),
    Refresh,
    Sort(Sort),
    Add {
        paths: Vec<PathBuf>,
        exclude: bool,
    },
    Toggle(i64, bool),
    Remove(i64),
    Offset(usize),
    Reset(Token),
    DismissError,
    Review(Action, Option<Token>),
    External {
        page: Page,
        token: Token,
        request: external::Request,
    },
}

impl Library {
    pub fn start(context: egui::Context) -> Self {
        let (commands, requests) = mpsc::channel();
        let (updates, receiver) = mpsc::sync_channel(2);
        thread::spawn(move || {
            let result =
                Worker::open().and_then(|mut worker| worker.run(&requests, &updates, &context));
            if let Err(error) = result {
                let state = Snapshot {
                    error: Some(error.to_string()),
                    ..Snapshot::default()
                };
                let _ = updates.send((state, true));
            }
            drop(updates);
            context.request_repaint();
        });
        Self {
            state: Snapshot::default(),
            busy: true,
            failed: false,
            commands,
            updates: receiver,
        }
    }

    pub fn send(&mut self, command: Command) {
        if !self.busy && !self.failed {
            self.busy = self.commands.send(command).is_ok();
        }
    }

    /// Only a response to a command can unlock input. A scan update
    /// might already have been in flight when the user made a decision.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        loop {
            match self.updates.try_recv() {
                Ok((state, ack)) => {
                    changed |= self.state.preview() != state.preview();
                    self.state = state;
                    if ack {
                        self.busy = false;
                    }
                }
                Err(TryRecvError::Empty) => return changed,
                Err(TryRecvError::Disconnected) => {
                    self.failed = true;
                    self.state
                        .error
                        .get_or_insert_with(|| "Library worker stopped.".into());
                    return changed;
                }
            }
        }
    }
}

struct Worker {
    catalog: Catalog,
    state: Snapshot,
    scan: Option<Receiver<Batch>>,
    history: Vec<Token>,
    position: usize,
    pass: Option<i64>,
}

impl Worker {
    fn open() -> Result<Self> {
        let directory = dirs::data_local_dir()
            .ok_or("Cannot locate the local data directory.")?
            .join("Plum");
        fs::create_dir_all(&directory)?;
        Self::new(Catalog::open(&directory.join("index.sqlite3"))?)
    }

    fn new(catalog: Catalog) -> Result<Self> {
        let sort = catalog.sort()?;
        let mut worker = Self {
            catalog,
            state: Snapshot {
                sort,
                ..Snapshot::default()
            },
            scan: None,
            history: Vec::new(),
            position: 0,
            pass: None,
        };
        worker.refresh()?;
        if worker
            .state
            .sources
            .iter()
            .any(|(s, _)| s.enabled && !s.exclude)
        {
            worker.state.page = Page::Review;
        }
        Ok(worker)
    }

    fn run(
        &mut self,
        commands: &Receiver<Command>,
        updates: &SyncSender<(Snapshot, bool)>,
        context: &egui::Context,
    ) -> Result<()> {
        self.update_snapshot()?;
        updates.send((self.state.clone(), true))?;
        context.request_repaint();
        let mut last_update = Instant::now();
        let mut pending = false;
        loop {
            let request = if let Some(scan) = &self.scan {
                match commands.try_recv() {
                    Ok(command) => Some(command),
                    Err(TryRecvError::Disconnected) => break,
                    Err(TryRecvError::Empty) => {
                        // Bound command latency even on a stalled disk.
                        match scan.recv_timeout(Duration::from_millis(10)) {
                            Ok(batch) => {
                                self.receive(batch)?;
                                pending = true;
                            }
                            Err(RecvTimeoutError::Timeout) if !pending => continue,
                            Err(RecvTimeoutError::Timeout) => {}
                            Err(RecvTimeoutError::Disconnected) => {
                                return Err("Folder scan stopped unexpectedly.".into());
                            }
                        }
                        None
                    }
                }
            } else {
                let Ok(command) = commands.recv() else { break };
                Some(command)
            };
            let ack = request.is_some();
            if let Some(command) = request {
                self.state.error = None;
                if let Err(error) = self.handle(command) {
                    self.state.error = Some(error.to_string());
                }
            } else if self.state.scanning && last_update.elapsed() < Duration::from_millis(100) {
                // PERF: Coalesce scan progress instead of waking the
                // renderer and querying totals for every batch.
                continue;
            }
            self.update_snapshot()?;
            if updates.send((self.state.clone(), ack)).is_err() {
                break;
            }
            pending = false;
            last_update = Instant::now();
            context.request_repaint();
        }
        Ok(())
    }

    fn handle(&mut self, command: Command) -> Result<()> {
        match command {
            Command::Show(page) => {
                self.state.page = page;
                self.state.offset = 0;
                if page == Page::Review {
                    self.revalidate()?;
                }
            }
            Command::Add { paths, exclude } => {
                self.catalog.add(&paths, exclude)?;
                self.refresh()?;
            }
            Command::Toggle(id, enabled) => {
                self.catalog.toggle(id, enabled)?;
                self.refresh()?;
            }
            Command::Remove(id) => {
                self.catalog.remove(id)?;
                self.refresh()?;
            }
            Command::Refresh => self.refresh()?,
            Command::Sort(sort) => {
                self.catalog.set_sort(sort)?;
                self.state.sort = sort;
            }
            Command::Offset(offset) => self.state.offset = offset,
            Command::Reset(token) => self.catalog.reset(token)?,
            Command::DismissError => {}
            Command::External {
                page,
                token,
                request,
            } => match self.external_file(page, token, &request.path) {
                Ok(file) => request.start(Some(file)),
                Err(error) => request.reject(error),
            },
            Command::Review(action, target) => {
                if let Err(error) = self.review(action, target) {
                    self.withdraw_offline_sources()?;
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    fn external_file(&self, page: Page, token: Token, path: &Path) -> Result<Observation> {
        // A refresh can change a path without changing its revision.
        // Bind the request to the exact row or preview that was shown.
        let visible = match page {
            Page::Review => self
                .state
                .current
                .as_ref()
                .is_some_and(|item| item.token == token && item.path == path),
            Page::Kept | Page::Rejected => self
                .state
                .rows
                .iter()
                .any(|row| row.available && row.token == token && row.path == path),
            Page::Folders => false,
        };
        if self.state.page == page
            && visible
            && let Some(file) = self.catalog.lookup(token)?
            && file.path == path
        {
            return Ok(file);
        }
        Err("File changed or unavailable. Refresh to try again.".into())
    }

    fn refresh(&mut self) -> Result<()> {
        let sources = self.catalog.sources()?;
        self.revalidate()?;
        self.catalog.begin_scan()?;
        if let Some(item) = &self.state.current {
            if scan::can_pin(&item.path, &sources) {
                self.catalog.pin(item.token)?;
            } else {
                self.state.current = None;
            }
        }
        self.state.found = 0;
        self.state.problems = 0;
        self.state.last_problem = None;
        self.state.scanning = true;
        self.state.sources = sources.iter().cloned().map(|s| (s, None)).collect();
        // Replacing the receiver cancels the previous generation. Its
        // outstanding batches cannot enter the new selection.
        let (send, receive) = mpsc::sync_channel(2);
        self.scan = Some(receive);
        thread::spawn(move || scan::scan_sources(&sources, |batch| send.send(batch).is_ok()));
        Ok(())
    }

    fn receive(&mut self, batch: Batch) -> Result<()> {
        match batch {
            Batch::Status(id, status) => {
                if let Some((source, current)) = self
                    .state
                    .sources
                    .iter_mut()
                    .find(|(source, _)| source.id == id)
                {
                    if matches!(*current, Some(Status::Online | Status::Uncertain))
                        && matches!(
                            status,
                            Status::WrongVolume | Status::Replaced | Status::Offline
                        )
                    {
                        self.catalog.withdraw(&source.path)?;
                    }
                    *current = Some(status);
                }
            }
            Batch::Files(files) => {
                self.catalog.merge(&files)?;
                self.state.found += files.len();
            }
            Batch::Problem(path, reason) => {
                self.state.problems += 1;
                self.state.last_problem = Some(format!("{} — {reason}", path.display()));
            }
            Batch::Finished => {
                self.scan = None;
                self.state.scanning = false;
                if self.state.problems == 0
                    && self.state.sources.iter().all(|(_, status)| {
                        matches!(
                            status,
                            Some(Status::Online | Status::Uncertain | Status::Excluded)
                        )
                    })
                {
                    let sources = self
                        .state
                        .sources
                        .iter()
                        .map(|(s, _)| s.clone())
                        .collect::<Vec<_>>();
                    self.catalog.finish_scan(&sources)?;
                }
                self.revalidate()?;
            }
        }
        Ok(())
    }

    fn update_snapshot(&mut self) -> Result<()> {
        if let Some(item) = &self.state.current
            && self.catalog.current(item.token.id)? != Some(item.token)
        {
            self.state.current = None;
        }
        if self.state.page == Page::Review && self.state.current.is_none() {
            self.advance(false)?;
        }
        let counts = self.catalog.counts()?;
        self.state.remaining = counts.remaining;
        if let Some(limit) = self.pass {
            self.state.remaining += self.catalog.pass_remaining(limit)?;
        }
        self.state.skipped = counts.skipped;
        self.state.kept = counts.kept;
        self.state.rejected = counts.rejected;
        self.state.undo = self.catalog.undo_target()?;
        if matches!(self.state.page, Page::Kept | Page::Rejected) {
            let kept = self.state.page == Page::Kept;
            let total = if kept { counts.kept } else { counts.rejected };
            self.state.offset = self
                .state
                .offset
                .min(total.saturating_sub(1) / PAGE_SIZE * PAGE_SIZE);
            self.state.rows = self.catalog.saved(kept, self.state.offset, PAGE_SIZE)?;
            self.state.has_more = self.state.offset + PAGE_SIZE < total;
        }
        Ok(())
    }

    fn review(&mut self, action: Action, target: Option<Token>) -> Result<()> {
        let current = self.state.current.as_ref().map(|item| item.token);
        if !matches!(action, Action::Undo) && current != target {
            return Err("The file changed before the action arrived.".into());
        }
        match action {
            Action::Decide(decision) => {
                if let Some(token) = target {
                    self.catalog.decide(token, decision)?;
                    self.state.current = None;
                }
            }
            Action::Undo => {
                if let Some(token) = target {
                    let restored = self.catalog.undo(token)?;
                    if let Some(file) = self.catalog.lookup(restored)? {
                        self.present(restored, &file)?;
                    }
                }
            }
            Action::ReviewSkipped if current.is_none() => {
                self.pass = self.catalog.skip_limit()?;
                self.catalog.begin_pass()?;
            }
            Action::Next => self.browse(true)?,
            Action::Previous => self.browse(false)?,
            _ => {}
        }
        Ok(())
    }

    fn browse(&mut self, forward: bool) -> Result<()> {
        let mut position = if self.state.current.is_none() {
            self.history.len()
        } else {
            self.position
        };
        loop {
            let next = if forward {
                position.checked_add(1)
            } else {
                position.checked_sub(1)
            };
            let Some(index) = next.filter(|&index| index < self.history.len()) else {
                break;
            };
            position = index;
            let previous = self.history[index];
            if let Some(token) = self.catalog.current(previous.id)?
                && token.revision == previous.revision
                && let Some(file) = self.catalog.verify(token)?
            {
                self.position = index;
                self.present(token, &file)?;
                return Ok(());
            }
        }
        if forward && self.state.current.is_some() {
            self.advance(true)?;
        }
        Ok(())
    }

    fn advance(&mut self, unvisited: bool) -> Result<()> {
        while let Some(token) =
            self.catalog
                .next_candidate(self.state.sort, self.pass, unvisited)?
        {
            if let Some(file) = self.catalog.verify(token)? {
                self.present(token, &file)?;
                return Ok(());
            }
            self.withdraw_offline_sources()?;
        }
        if !unvisited && !self.state.scanning {
            self.pass = None;
        }
        Ok(())
    }

    fn present(&mut self, token: Token, file: &Observation) -> Result<()> {
        self.catalog.visit(token)?;
        let details = self.catalog.details(token)?;
        self.position = if let Some(index) = self
            .history
            .iter()
            .rposition(|old| old.id == token.id && old.revision == token.revision)
        {
            index
        } else {
            self.history.push(token);
            self.history.len() - 1
        };
        self.state.current = Some(Item {
            token,
            path: file.path.clone(),
            details,
        });
        Ok(())
    }

    fn revalidate(&mut self) -> Result<()> {
        if let Some(item) = &self.state.current
            && self.catalog.verify(item.token)?.is_none()
        {
            self.state.current = None;
            self.withdraw_offline_sources()?;
        }
        Ok(())
    }

    fn withdraw_offline_sources(&mut self) -> Result<()> {
        // PERF: A disconnected drive can invalidate thousands of
        // candidates. Remove them together after the first failed
        // lookup. During a scan the walker rechecks every root.
        if self.scan.is_none() {
            for (source, status) in &mut self.state.sources {
                if matches!(status, Some(Status::Online | Status::Uncertain))
                    && matches!(source.path.try_exists(), Ok(false))
                {
                    self.catalog.withdraw(&source.path)?;
                    *status = Some(Status::Offline);
                }
            }
        }
        Ok(())
    }
}

impl Snapshot {
    fn preview(&self) -> Option<(i64, i64, &std::path::Path)> {
        if self.page != Page::Review {
            return None;
        }
        self.current
            .as_ref()
            .map(|item| (item.token.id, item.token.revision, item.path.as_path()))
    }

    pub fn summary(&self) -> String {
        if self.scanning {
            return "Looking for more files…".into();
        }
        let mut roots = self
            .sources
            .iter()
            .filter(|(s, _)| s.enabled && !s.exclude)
            .peekable();
        if roots.peek().is_none() {
            return "Choose folders to start reviewing".into();
        }
        if roots
            .clone()
            .any(|(_, status)| *status == Some(Status::Replaced))
        {
            return "A folder was replaced · Check Folders".into();
        }
        if roots.all(|(_, status)| matches!(status, Some(Status::Offline | Status::WrongVolume))) {
            return "Selected drives are offline".into();
        }
        if self.problems > 0 {
            return "Scan incomplete · Check Folders for details".into();
        }
        if self.skipped > 0 {
            return format!("{} skipped", self.skipped);
        }
        if self.found == 0 {
            return "No media in the selected folders".into();
        }
        format!(
            "Review complete   ·   {} kept   ·   {} rejected",
            self.kept, self.rejected
        )
    }
}
