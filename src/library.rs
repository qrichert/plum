//! Run library commands and background discovery without blocking egui.

use std::fs;
use std::io::{BufWriter, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TryRecvError};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;

use crate::Action;
use crate::catalog::{
    Catalog, CopyAction, DuplicateExport, DuplicateTotals, HashSpeed, LibraryProgress,
    PreparedFolder, Result, ReviewFilters, Saved, Selection, Sort, Token, Totals, Warnings,
};
use crate::external;
use crate::identity::Observation;
use crate::review::Decision;
use crate::scan::{self, Batch, Source, Status};

mod copies;
mod hashing;
#[cfg(test)]
mod tests;
mod trash;

use copies::CopyReview;
use hashing::Hashing;
use trash::{Check, Verifier};

pub const PAGE_SIZE: usize = 32;

pub struct Library {
    pub state: Snapshot,
    pending: usize,
    pub failed: bool,
    commands: Sender<Command>,
    updates: UpdateReceiver,
    playback_busy: Arc<AtomicBool>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Page {
    #[default]
    Folders,
    Review,
    Kept,
    Skipped,
    Rejected,
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub page: Page,
    pub sources: Vec<(Source, Option<Status>)>,
    pub sort: Sort,
    pub grid_view: bool,
    // Unknown until the library opens, including after a retry.
    pub sound_enabled: Option<bool>,
    pub initial_volume: Option<f64>,
    pub filters: ReviewFilters,
    pub scanning: bool,
    pub found: usize,
    pub problems: usize,
    pub last_problem: Option<String>,
    pub error: Option<String>,
    pub remaining: usize,
    pub remaining_bytes: u64,
    pub saved_bytes: u64,
    pub queue_position: Option<usize>,
    pub skipped: usize,
    pub kept: usize,
    pub saved_selected: usize,
    pub rejected: usize,
    pub rows: Vec<Saved>,
    pub selection: Totals,
    pub inspection: Option<Inspection>,
    pub trash_report: Option<TrashReport>,
    pub offset: usize,
    pub has_more: bool,
    pub current: Option<Item>,
    pub resume: Option<(Token, f64)>,
    pub undo: Option<Token>,
    pub copy_marker: CopyMarker,
    pub copies: Option<CopyPage>,
    pub folder_decision: Option<Arc<PreparedFolder>>,
    pub hashing: HashProgress,
    pub duplicate_totals: Option<DuplicateTotals>,
    pub library_progress: Option<LibraryProgress>,
    pub trashed_bytes: Option<u64>,
}

#[derive(Clone, Copy, Debug)]
pub enum Inspection {
    Checking {
        checked: usize,
        total: usize,
    },
    Ready {
        id: u64,
        warnings: Warnings,
        direct: bool,
    },
    Moving {
        total: usize,
        moved: usize,
        failed: usize,
    },
}

#[derive(Clone, Copy, Debug)]
pub struct TrashReport {
    pub total: usize,
    pub moved: usize,
    pub failed: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CopyMarker {
    #[default]
    None,
    Available(usize),
    Reviewing(usize),
}

#[derive(Clone, Debug, Default)]
pub struct HashProgress {
    pub speed: HashSpeed,
    pub paused: bool,
    pub completed: usize,
    pub total: usize,
    pub active: bool,
    pub errors: usize,
    pub waiting: usize,
    pub completed_bytes: u64,
    pub total_bytes: u64,
    pub file_bytes: Option<(u64, u64)>,
    pub bytes_per_second: Option<u64>,
    pub eta: Option<Duration>,
}

impl HashProgress {
    pub fn checked_bytes(&self) -> u64 {
        self.completed_bytes + self.file_bytes.map_or(0, |(read, _)| read)
    }

    fn clear_rate(&mut self) {
        self.bytes_per_second = None;
        self.eta = None;
    }
}

#[derive(Debug)]
pub struct PreparedCopies {
    pub action: CopyAction,
    pub peers: Vec<Token>,
    pub unchanged: usize,
}

#[derive(Clone, Debug)]
pub struct CopyPage {
    pub prepared: Option<Arc<PreparedCopies>>,
    pub totals: DuplicateTotals,
    pub origin: Token,
    pub rows: Vec<CopyRow>,
    pub previous: bool,
    pub next: bool,
}

#[derive(Clone, Debug)]
pub struct CopyRow {
    pub token: Token,
    pub path: PathBuf,
    pub status: Status,
    pub hard_link: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CopyDirection {
    First,
    Next,
    Previous,
}

#[derive(Clone, Debug)]
pub struct Item {
    pub token: Token,
    pub path: PathBuf,
    pub details: String,
}

pub enum SavedAction {
    File(Token, PathBuf, bool),
    Folder(Token, PathBuf, PathBuf),
    Clear,
    ReturnSelected,
}

#[derive(Clone, Copy)]
pub enum PathExport {
    Saved(Decision),
    Duplicates(DuplicateExport),
}

pub enum Command {
    Shutdown(Option<(Token, f64)>, Option<f64>),
    Show(Page),
    Refresh,
    Sort(Sort),
    GridView(bool),
    ExportPaths(PathExport, PathBuf),
    Sound(bool),
    Filter(ReviewFilters),
    Add {
        paths: Vec<PathBuf>,
        exclude: bool,
    },
    Toggle(i64, bool),
    Remove(i64),
    SavedWindow(Range<usize>),
    Reset(Token, PathBuf),
    Saved(SavedAction),
    Select(Selection, bool),
    SelectOnly(Page, Token, PathBuf),
    UnmarkSelected,
    Inspect,
    PrepareTrash,
    CloseInspection,
    MoveToTrash(u64),
    StopTrash,
    DismissError,
    HashPause(bool),
    HashSpeed(HashSpeed),
    Copies(Token, CopyDirection),
    PrepareCopies(Token, CopyAction),
    ConfirmCopies(Token, Arc<PreparedCopies>),
    PrepareFolder(Token, Decision, bool),
    ConfirmFolder(Arc<PreparedFolder>),
    CancelFolder,
    ReviewCopies(Token),
    EndCopies,
    RevealCopy {
        origin: Token,
        token: Token,
        request: external::Request,
    },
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
        let (updates, receiver) = update_channel(context.clone());
        let playback_busy = Arc::new(AtomicBool::new(false));
        let busy = Arc::clone(&playback_busy);
        thread::spawn(move || {
            let result = Worker::open().and_then(|mut worker| {
                worker.hashing.playback_busy = busy;
                worker.run(&requests, &updates)
            });
            if let Err(error) = result {
                let state = Snapshot {
                    error: Some(error.to_string()),
                    ..Snapshot::default()
                };
                let _ = updates.send(state, true);
            }
            drop(updates);
            context.request_repaint();
        });
        Self {
            state: Snapshot::default(),
            // The first worker snapshot acknowledges startup.
            pending: 1,
            failed: false,
            commands,
            updates: receiver,
            playback_busy,
        }
    }

    pub fn set_playback_busy(&self, busy: bool) {
        self.playback_busy.store(busy, Ordering::Relaxed);
    }

    pub const fn busy(&self) -> bool {
        self.pending > 0
    }

    pub fn send(&mut self, command: Command) {
        // Filters are absolute settings, so successive edits can
        // queue safely. Decisions must wait for the final preview.
        if !self.failed
            && (!self.busy() || matches!(command, Command::Filter(_)))
            && self.commands.send(command).is_ok()
        {
            self.pending += 1;
        }
    }

    /// Only a response to a command can unlock input. A scan update
    /// might already have been in flight when the user made a decision.
    pub fn poll(&mut self) -> (bool, Option<(Token, f64)>) {
        let mut changed = false;
        let mut resume = None;
        loop {
            match self.updates.try_recv() {
                Ok(mut update) => {
                    changed |=
                        update.preview_changed || self.state.preview() != update.state.preview();
                    resume = update.state.resume.take().or(resume);
                    self.state = update.state;
                    self.pending = self.pending.saturating_sub(update.replies);
                }
                Err(TryRecvError::Empty) => return (changed, resume),
                Err(TryRecvError::Disconnected) => {
                    self.failed = true;
                    self.state
                        .error
                        .get_or_insert_with(|| "Library worker stopped.".into());
                    return (changed, resume);
                }
            }
        }
    }

    pub fn shutdown(&self, position: Option<(Token, f64)>, volume: Option<f64>) {
        // The sender disconnects after the final save or its error.
        if self
            .commands
            .send(Command::Shutdown(position, volume))
            .is_ok()
        {
            while let Some(update) = self.updates.recv() {
                if let Some(error) = update.state.error {
                    eprintln!("Library error during shutdown: {error}");
                }
            }
        }
    }
}

struct Update {
    state: Snapshot,
    replies: usize,
    preview_changed: bool,
}

struct UpdateSender {
    latest: Arc<Mutex<Option<Update>>>,
    ready: SyncSender<()>,
    context: egui::Context,
}

struct UpdateReceiver {
    latest: Arc<Mutex<Option<Update>>>,
    ready: Receiver<()>,
}

// PERF: A covered window can stop polling indefinitely. Keep only
// the latest snapshot and one wakeup so discovery and hashing never
// wait for a redraw or accumulate a backlog of obsolete frames.
fn update_channel(context: egui::Context) -> (UpdateSender, UpdateReceiver) {
    let latest = Arc::default();
    let (send, ready) = mpsc::sync_channel(1);
    let sender = UpdateSender {
        latest: Arc::clone(&latest),
        ready: send,
        context,
    };
    (sender, UpdateReceiver { latest, ready })
}

impl UpdateSender {
    fn send(&self, state: Snapshot, ack: bool) -> Result<()> {
        let mut next = Update {
            state,
            replies: usize::from(ack),
            preview_changed: false,
        };
        let mut latest = self.latest.lock().unwrap();
        if let Some(previous) = latest.as_ref() {
            // A preview can change and return to the same file.
            // Resume and replies are also absent from later progress.
            next.preview_changed =
                previous.preview_changed || previous.state.preview() != next.state.preview();
            next.state.resume = next.state.resume.or(previous.state.resume);
            next.replies += previous.replies;
        }
        let previous = latest.replace(next);
        drop(latest);
        if previous.is_none() {
            self.ready.try_send(())?;
            self.context.request_repaint();
        }
        Ok(())
    }
}

impl UpdateReceiver {
    fn try_recv(&self) -> std::result::Result<Update, TryRecvError> {
        self.ready.try_recv()?;
        Ok(self.take())
    }

    fn recv(&self) -> Option<Update> {
        self.ready.recv().ok()?;
        Some(self.take())
    }

    // Take the wakeup first. Until the slot is empty the worker can
    // replace its contents without sending a second wakeup.
    fn take(&self) -> Update {
        self.latest
            .lock()
            .unwrap()
            .take()
            .expect("One update per wakeup")
    }
}

struct Visit {
    token: Token,
    copy: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VisitKind {
    Queue,
    Undo,
    Copy,
}

struct Worker {
    catalog: Catalog,
    state: Snapshot,
    scan: Option<Receiver<Batch>>,
    history: Vec<Visit>,
    position: usize,
    explicit_preview: bool,
    pass: Option<i64>,
    hashing: Hashing,
    queue_changed: bool,
    last_totals: Instant,
    copy_review: Option<CopyReview>,
    check: Option<Check>,
    verifier: Option<SyncSender<Verifier>>,
    saved_window: Range<usize>,
    return_window: Range<usize>,
    inspection_id: u64,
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
        let hash_speed = catalog.hash_speed()?;
        let grid_view = catalog.grid_view()?;
        let sound_enabled = catalog.sound_enabled()?;
        let initial_volume = catalog.volume()?;
        let filters = catalog.filters()?;
        let mut worker = Self {
            catalog,
            state: Snapshot {
                sort,
                hashing: HashProgress {
                    speed: hash_speed,
                    ..HashProgress::default()
                },
                grid_view,
                sound_enabled: Some(sound_enabled),
                initial_volume: Some(initial_volume),
                filters,
                ..Snapshot::default()
            },
            scan: None,
            history: Vec::new(),
            position: 0,
            explicit_preview: false,
            pass: None,
            hashing: Hashing::new(hash_speed),
            queue_changed: false,
            last_totals: Instant::now(),
            copy_review: None,
            check: None,
            verifier: None,
            saved_window: 0..PAGE_SIZE,
            return_window: 0..PAGE_SIZE,
            inspection_id: 0,
        };
        worker.refresh()?;
        if let Some(path) = worker.catalog.interrupted_trash.take() {
            worker.state.error = Some(format!(
                "Move interrupted for {}. Check Trash or review the file again. No moves will be retried.",
                path.display(),
            ));
        }
        let sources = worker.catalog.sources()?;
        worker.state.page = match worker.catalog.saved_tab()?.as_deref() {
            Some("review") => Page::Review,
            Some("kept") => Page::Kept,
            Some("skipped") => Page::Skipped,
            Some("rejected") => Page::Rejected,
            None if sources.iter().any(|s| s.enabled && !s.exclude) => Page::Review,
            _ => Page::Folders,
        };
        if let Some(point) = worker.catalog.resume_point(&sources)? {
            worker.pass = point.pass;
            worker.present(point.item.token, &point.item.file, VisitKind::Queue)?;
            worker.state.resume = point.seconds.map(|seconds| (point.item.token, seconds));
        }
        Ok(worker)
    }

    fn run(&mut self, commands: &Receiver<Command>, updates: &UpdateSender) -> Result<()> {
        self.update_snapshot()?;
        updates.send(self.state.clone(), true)?;
        self.state.resume = None;
        let mut last_update = Instant::now();
        let mut pending = false;
        loop {
            // Freeze evidence during inspection. A pending hash result
            // can wait without changing the saved pause preference.
            let hashing = self.state.hashing.active
                && self.scan.is_none()
                && self.state.inspection.is_none()
                && self.state.folder_decision.is_none();
            let moving = matches!(self.state.inspection, Some(Inspection::Moving { .. }));
            let request = if moving || self.check.is_some() {
                match commands.try_recv() {
                    Ok(command) => Some(command),
                    Err(TryRecvError::Disconnected) => break,
                    Err(TryRecvError::Empty) => {
                        if moving {
                            self.trash_step(crate::trash::move_file)?;
                            pending = true;
                        } else {
                            pending |= self.check_step()?;
                        }
                        if !pending {
                            continue;
                        }
                        None
                    }
                }
            } else if hashing {
                // PERF: A page of singletons needs no disk reads.
                // Yield between pages to bound catalog CPU use too.
                let wait = if self.hashing.between_pages() {
                    Duration::from_millis(5)
                } else {
                    Duration::ZERO
                };
                match commands.recv_timeout(wait) {
                    Ok(command) => Some(command),
                    Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => {
                        pending |= self.hash_step()?;
                        if !pending {
                            continue;
                        }
                        None
                    }
                }
            } else if let Some(scan) = &self.scan {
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
                if matches!(command, Command::Shutdown(..)) {
                    return self.handle(command);
                }
                self.state.error = None;
                if let Err(error) = self.handle(command) {
                    self.state.error = Some(error.to_string());
                }
            } else if (self.check.is_some()
                || matches!(self.state.inspection, Some(Inspection::Moving { .. }))
                || self.state.scanning
                || (hashing && self.state.hashing.active))
                && last_update.elapsed() < Duration::from_millis(100)
            {
                // PERF: Coalesce scan progress instead of waking the
                // renderer and querying totals for every batch.
                continue;
            }
            // PERF: New matches can affect filters or restore marks.
            // Keep that signal across coalesced hash results.
            if hashing && !ack && !self.queue_changed {
                self.update_copies()?;
            } else {
                self.update_snapshot()?;
            }
            if updates.send(self.state.clone(), ack).is_err() {
                break;
            }
            pending = false;
            last_update = Instant::now();
        }
        Ok(())
    }

    fn handle(&mut self, command: Command) -> Result<()> {
        if matches!(self.state.inspection, Some(Inspection::Moving { .. }))
            && !matches!(command, Command::StopTrash | Command::Shutdown(..))
        {
            return Err("Stop the move before changing the library.".into());
        }
        // A preview is valid only until the next command. Changing
        // scope replaces it and dismissing it leaves no live handle.
        if !matches!(command, Command::ConfirmFolder(_)) {
            self.state.folder_decision = None;
        }
        match command {
            Command::Shutdown(position, volume) => self.save_session(position, volume)?,
            Command::Show(page) => self.show_page(page)?,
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
            Command::GridView(enabled) => {
                self.catalog.set_grid_view(enabled)?;
                self.state.grid_view = enabled;
            }
            Command::Sound(enabled) => {
                self.catalog.set_sound_enabled(enabled)?;
                self.state.sound_enabled = Some(enabled);
            }
            Command::Filter(filters) => {
                if self.state.filters != filters {
                    self.catalog.set_filters(filters)?;
                    self.state.filters = filters;
                    self.copy_review = None;
                    self.state.copies = None;
                    // A detour belongs to the previous selection.
                    // Keep the skipped pass trail for corrections.
                    self.explicit_preview = false;
                    for visit in &mut self.history {
                        visit.copy = false;
                    }
                }
            }
            Command::SavedWindow(window) => self.set_saved_window(window)?,
            Command::ExportPaths(source, path) => self.export_paths(source, &path)?,
            Command::Reset(token, path) => self.return_to_review(token, &path)?,
            Command::Saved(action) => self.saved_action(action)?,
            Command::Select(target, selected) => self.select(&target, selected)?,
            Command::SelectOnly(page, token, path) => self.select_only(page, token, &path)?,
            Command::UnmarkSelected => self.unmark_selected()?,
            Command::Inspect => self.inspect(false)?,
            Command::PrepareTrash => self.inspect(true)?,
            Command::CloseInspection => self.close_inspection()?,
            Command::MoveToTrash(id) => self.confirm_trash(id)?,
            Command::StopTrash => self.finish_trash()?,
            Command::DismissError | Command::CancelFolder => {}
            Command::HashPause(paused) => self.pause_hashing(paused)?,
            Command::HashSpeed(speed) => self.set_hash_speed(speed)?,
            Command::Copies(origin, direction) => self.show_copies(origin, direction)?,
            Command::PrepareCopies(origin, action) => self.prepare_copies(origin, action)?,
            Command::ConfirmCopies(origin, prepared) => self.confirm_copies(origin, &prepared)?,
            Command::PrepareFolder(origin, decision, recursive) => {
                self.prepare_folder(origin, decision, recursive)?;
            }
            Command::ConfirmFolder(prepared) => self.confirm_folder(&prepared)?,
            Command::ReviewCopies(origin) => self.start_copies(origin)?,
            Command::EndCopies => self.copy_review = None,
            Command::RevealCopy {
                origin,
                token,
                request,
            } => match self.reveal_copy(origin, token, &request.path) {
                Ok(file) => request.start(Some(file)),
                Err(error) => request.reject(error),
            },
            Command::External {
                page,
                token,
                request,
            } => match self.external_file(page, token, &request.path) {
                Ok(file) => request.start(Some(file)),
                Err(error) => request.reject(error),
            },
            Command::Review(..) if self.state.inspection.is_some() => {
                return Err("Close the inspection before reviewing files.".into());
            }
            Command::Review(action, target) => {
                if let Err(error) = self.review(action, target) {
                    self.withdraw_offline_sources()?;
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    fn export_paths(&self, source: PathExport, path: &Path) -> Result<()> {
        let page = match source {
            PathExport::Saved(Decision::Keep) => Page::Kept,
            PathExport::Saved(Decision::Skip) => Page::Skipped,
            PathExport::Saved(Decision::Delete) => Page::Rejected,
            PathExport::Duplicates(_) => Page::Folders,
        };
        if self.state.page != page || self.state.scanning || self.state.inspection.is_some() {
            return Err("Return to the requested tab after scanning to export paths.".into());
        }
        if !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("txt"))
        {
            return Err("Choose a .txt file for the exported paths.".into());
        }
        // A late encoding or write error must leave an existing list
        // intact. Keep the temporary file on the same filesystem.
        let temporary = path.with_file_name(format!(".plum-{:016x}.tmp", fastrand::u64(..)));
        let file = fs::File::create_new(&temporary)?;
        let save = || -> Result<()> {
            let mut writer = BufWriter::new(file);
            match source {
                PathExport::Saved(decision) => self.catalog.export_paths(decision, &mut writer)?,
                PathExport::Duplicates(mode) => {
                    self.catalog.export_duplicates(mode, &mut writer)?;
                }
            }
            writer.flush()?;
            drop(writer);
            fs::rename(&temporary, path)?;
            Ok(())
        };
        save().inspect_err(|_| {
            let _ = fs::remove_file(temporary);
        })
    }

    fn set_saved_window(&mut self, window: Range<usize>) -> Result<()> {
        if window.is_empty() {
            return Err("Choose a nonempty range of saved files.".into());
        }
        self.saved_window = window;
        Ok(())
    }

    fn show_page(&mut self, page: Page) -> Result<()> {
        self.clear_selections()?;
        if page == Page::Rejected && self.scan.is_none() {
            self.catalog.begin_rejections()?;
        }
        self.state.page = page;
        self.state.rows.clear();
        self.state.saved_bytes = 0;
        self.state.offset = 0;
        self.state.has_more = false;
        self.saved_window = 0..PAGE_SIZE;
        if page == Page::Review {
            self.revalidate()?;
        }
        Ok(())
    }

    fn save_session(&self, position: Option<(Token, f64)>, volume: Option<f64>) -> Result<()> {
        let tab = match self.state.page {
            Page::Review => "review",
            Page::Folders => "folders",
            Page::Kept => "kept",
            Page::Skipped => "skipped",
            Page::Rejected => "rejected",
        };
        let current = self.state.current.as_ref().map(|item| item.token);
        // A navigation command can finish after the last painted
        // frame. Never apply the outgoing time to its successor.
        let seconds = position
            .filter(|(token, time)| Some(*token) == current && time.is_finite() && *time > 0.0)
            .map(|(_, time)| time);
        self.catalog
            .save_session(tab, current, self.pass, seconds, volume)
    }

    fn clear_selections(&mut self) -> Result<()> {
        match self.state.page {
            Page::Rejected => self.leave_rejections()?,
            Page::Kept | Page::Skipped => {
                self.catalog.clear_saved_selection()?;
                self.state.saved_selected = 0;
            }
            _ => {}
        }
        Ok(())
    }

    fn saved_action(&mut self, action: SavedAction) -> Result<()> {
        if !matches!(self.state.page, Page::Kept | Page::Skipped) || self.scan.is_some() {
            return Err("Open Kept or Skipped after scanning to select files.".into());
        }
        let saved = |token: Token, path: &Path| {
            self.state
                .rows
                .iter()
                .find(|row| row.token == token && row.file.path == path)
                .ok_or("The list of saved files changed.")
        };
        match action {
            SavedAction::File(token, path, selected) => {
                saved(token, &path)?;
                self.catalog.select_saved_file(token, &path, selected)
            }
            SavedAction::Folder(token, path, folder) => {
                let row = saved(token, &path)?;
                if self.state.page != Page::Kept
                    || !self.state.kept_folders(row).any(|p| p == folder)
                {
                    return Err("Choose a listed folder containing this file.".into());
                }
                self.catalog.select_kept_folder(&row.file.volume, &folder)
            }
            SavedAction::Clear => self.clear_selections(),
            SavedAction::ReturnSelected => self.catalog.reset_selection(self.state.saved_selected),
        }
    }

    fn select_only(&mut self, page: Page, token: Token, path: &Path) -> Result<()> {
        if self.state.page != page || self.state.scanning || self.state.inspection.is_some() {
            return Err("Return to the saved tab after scanning to change the selection.".into());
        }
        if !self
            .state
            .rows
            .iter()
            .any(|row| row.token == token && row.file.path == path)
        {
            return Err("The list of saved files changed.".into());
        }
        match page {
            Page::Kept | Page::Skipped => self.catalog.select_only_saved_file(token, path),
            Page::Rejected => self.catalog.select_only_rejection(token, path),
            Page::Review | Page::Folders => {
                Err("Choose Kept, Skipped or Deleted to select files.".into())
            }
        }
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
            Page::Kept | Page::Skipped | Page::Rejected => self
                .state
                .rows
                .iter()
                .any(|row| row.available && row.token == token && row.file.path == path),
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
        self.clear_selections()?;
        self.state.library_progress = None;
        let sources = self.catalog.sources()?;
        self.hashing.cancel();
        self.state.hashing = HashProgress {
            speed: self.state.hashing.speed,
            paused: self.catalog.hashing_paused()?,
            ..HashProgress::default()
        };
        self.copy_review = None;
        self.state.copies = None;
        self.revalidate()?;
        self.catalog.begin_scan()?;
        if let Some(item) = &self.state.current {
            if scan::can_pin(&item.path, &sources, scan::Purpose::Preview) {
                self.catalog.pin(item.token, &item.path)?;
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
            Batch::Sidecars(files) => self.catalog.hide_sidecars(&files)?,
            Batch::Problem(path, reason) => {
                self.state.problems += 1;
                self.state.last_problem = Some(format!("{} — {reason}", path.display()));
            }
            Batch::Finished => {
                self.scan = None;
                self.state.scanning = false;
                self.catalog.finish_scan(&self.state.sources)?;
                self.revalidate()?;
                if self.state.page == Page::Rejected {
                    self.catalog.begin_rejections()?;
                }
                self.restart_hashing()?;
            }
        }
        Ok(())
    }

    fn update_snapshot(&mut self) -> Result<()> {
        self.queue_changed = false;
        if let Some(item) = &self.state.current
            && (self.catalog.current(item.token.id)? != Some(item.token)
                || (!self.explicit_preview && !self.catalog.matches_filters(item.token.id)?))
        {
            self.state.current = None;
        }
        if self.state.page == Page::Review && self.state.current.is_none() {
            self.advance(false)?;
        }
        self.update_copies()?;
        let counts = self.catalog.counts()?;
        self.state.queue_position = match (self.state.page, &self.state.current) {
            (Page::Review, Some(item)) => self.catalog.queue_position(
                item.token,
                self.state.sort,
                self.pass,
                counts.remaining,
            )?,
            _ => None,
        };
        self.state.remaining = counts.remaining;
        self.state.remaining_bytes = counts.remaining_bytes;
        if let Some(limit) = self.pass {
            let (count, bytes) = self.catalog.pass_remaining(limit)?;
            self.state.remaining += count;
            self.state.remaining_bytes += bytes;
        }
        self.state.skipped = counts.skipped;
        self.state.kept = counts.kept;
        self.state.rejected = counts.rejected;
        self.state.undo = self.catalog.undo_target()?;
        // PERF: Recount on entry, after scans and when a full hash
        // restores a decision on a moved file.
        if self.state.page != Page::Folders || self.state.scanning {
            self.state.library_progress = None;
        } else if self.state.library_progress.is_none() {
            self.state.library_progress = Some(self.catalog.library_progress()?);
        }
        if self.state.page == Page::Folders {
            self.state.trashed_bytes = Some(self.catalog.trashed_bytes()?);
        }
        if self.state.page == Page::Rejected && !self.state.scanning {
            self.update_rejections()?;
            self.state.saved_bytes = self.state.selection.bytes;
        } else {
            if matches!(self.state.page, Page::Kept | Page::Skipped) {
                self.state.saved_selected = self.catalog.saved_selected()?;
            }
            let (decision, total) = match self.state.page {
                Page::Kept => (Decision::Keep, counts.kept),
                Page::Skipped => (Decision::Skip, self.catalog.saved_skips()?),
                Page::Rejected => (Decision::Delete, counts.rejected),
                Page::Folders | Page::Review => return Ok(()),
            };
            let limit = self.update_saved_window(total);
            self.state.saved_bytes = self.catalog.saved_bytes(decision)?;
            self.state.rows = self.catalog.saved(decision, self.state.offset, limit)?;
        }
        Ok(())
    }

    fn update_saved_window(&mut self, total: usize) -> usize {
        let window = &mut self.saved_window;
        if window.start >= total {
            // Backfill the window if its rows disappeared, so there
            // is still content from which to scroll toward the top.
            let length = window.len();
            let start = total.saturating_sub(length);
            *window = start..start + length;
        }
        self.state.offset = window.start;
        self.state.has_more = window.end < total;
        window.end.min(total) - window.start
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
                    self.continue_after(token)?;
                }
            }
            Action::Undo => {
                if let Some(token) = target {
                    let restored = self.catalog.undo(token)?;
                    if let Some(file) = self.catalog.lookup(restored)? {
                        self.present(restored, &file, VisitKind::Undo)?;
                    }
                }
            }
            Action::ReviewSkipped if current.is_none() => {
                self.pass = self.catalog.skip_limit()?;
                self.catalog.begin_pass()?;
                // Skip order can differ from the first visit order.
                // Only retrace visits made in this pass.
                self.history.clear();
            }
            Action::Next => {
                // Leaving an exception resumes the filtered queue
                // even when there is no unvisited successor.
                self.explicit_preview = false;
                self.browse(true)?;
            }
            Action::Previous => self.browse(false)?,
            Action::First => self.jump(current, false)?,
            Action::Random => self.jump(current, true)?,
            _ => {}
        }
        Ok(())
    }

    fn prepare_folder(&mut self, origin: Token, decision: Decision, recursive: bool) -> Result<()> {
        if self.state.page != Page::Review
            || self.scan.is_some()
            || self.state.current.as_ref().map(|item| item.token) != Some(origin)
        {
            return Err("Choose a file in Review after scanning to decide a folder.".into());
        }
        let prepared = self.catalog.prepare_folder(origin, decision, recursive)?;
        self.state.folder_decision = Some(Arc::new(prepared));
        Ok(())
    }

    fn confirm_folder(&mut self, prepared: &Arc<PreparedFolder>) -> Result<()> {
        if !self
            .state
            .folder_decision
            .take()
            .is_some_and(|shown| Arc::ptr_eq(&shown, prepared))
        {
            return Err("Check the folder again before confirming.".into());
        }
        if let Err(error) = self.catalog.decide_folder(prepared) {
            self.withdraw_offline_sources()?;
            return Err(error);
        }
        self.state.copies = None;
        self.copy_review = None;
        self.state.current = None;
        self.continue_after(prepared.origin)
    }

    fn jump(&mut self, current: Option<Token>, random: bool) -> Result<()> {
        while let Some(next) = if random {
            self.catalog.random_candidate(current, self.pass)?
        } else {
            // First can revisit a pending file bypassed with Next.
            // Only fall back to skips once no fresh files remain.
            self.catalog.next_candidate(
                self.state.sort,
                Some(self.pass.unwrap_or(i64::MAX)),
                false,
            )?
        } {
            let Some(file) = self.catalog.verify(next)? else {
                self.withdraw_offline_sources()?;
                continue;
            };
            // A jump leaves any copy detour. The catalog still owns
            // decisions, undo, and the sorted correction history.
            self.copy_review = None;
            self.history.clear();
            if next.decision() == Some(Decision::Skip) && self.pass.is_none() {
                self.pass = self.catalog.skip_limit()?;
                self.catalog.begin_pass()?;
            }
            return self.present(next, &file, VisitKind::Queue);
        }
        Ok(())
    }

    fn continue_after(&mut self, token: Token) -> Result<()> {
        let anchor = self
            .copy_review
            .as_ref()
            .map_or(token, |review| review.group.origin);
        if self.advance_copy()? {
            return Ok(());
        }
        // A bypassed file is still pending, even if already visited.
        // Leave the preview empty at the end so the snapshot wraps
        // to the first pending file.
        while let Some(next) = self
            .catalog
            .pending_after(anchor, self.state.sort, self.pass)?
        {
            if let Some(file) = self.catalog.verify(next)? {
                return self.present(next, &file, VisitKind::Queue);
            }
            self.withdraw_offline_sources()?;
        }
        Ok(())
    }

    fn browse(&mut self, forward: bool) -> Result<()> {
        let origin = self.copy_review.as_ref().map(|review| review.group.origin);
        if forward && self.advance_copy()? {
            return Ok(());
        }
        if self.pass.is_none()
            && let Some(item) = &self.state.current
        {
            if forward && let Some(origin) = origin {
                return self.browse_selection(origin, true);
            }
            // An explicit copy detour may include unchecked files.
            // Only those edges follow visit order in a normal pass.
            let adjacent = self.adjacent(self.position, forward);
            if !self.history[self.position].copy && !adjacent.is_some_and(|visit| visit.copy) {
                return self.browse_selection(item.token, forward);
            }
        }
        let mut position = if self.state.current.is_none() {
            self.history.len()
        } else {
            self.position
        };
        while let Some(visit) = self.adjacent(position, forward) {
            let previous = visit.token;
            if let Some(token) = self.catalog.current(previous.id)?
                && token.revision == previous.revision
                && (visit.copy || self.catalog.matches_filters(token.id)?)
                && let Some(file) = self.catalog.verify(token)?
            {
                let kind = if visit.copy {
                    VisitKind::Copy
                } else {
                    VisitKind::Queue
                };
                return self.present(token, &file, kind);
            }
            position = if forward { position + 1 } else { position - 1 };
        }
        // A random jump can start in the middle of a skipped pass.
        // Follow skip order beyond either end of the visit history.
        if let Some(limit) = self.pass
            && let Some(item) = &self.state.current
            && item.token.decision() == Some(Decision::Skip)
            && !self.explicit_preview
        {
            let anchor = item.token;
            while let Some(next) = if forward {
                self.catalog
                    .pending_after(anchor, self.state.sort, Some(limit))?
            } else {
                self.catalog.previous_skip(anchor)?
            } {
                if let Some(file) = self.catalog.verify(next)? {
                    if !forward {
                        self.history.insert(
                            0,
                            Visit {
                                token: next,
                                copy: false,
                            },
                        );
                    }
                    return self.present(next, &file, VisitKind::Queue);
                }
                self.withdraw_offline_sources()?;
            }
        }
        if forward && self.state.current.is_some() {
            self.advance(true)?;
        }
        Ok(())
    }

    fn adjacent(&self, position: usize, forward: bool) -> Option<&Visit> {
        let index = if forward {
            position + 1
        } else {
            position.checked_sub(1)?
        };
        self.history.get(index)
    }

    fn browse_selection(&mut self, anchor: Token, forward: bool) -> Result<()> {
        while let Some(next) = self.catalog.browse(self.state.sort, anchor.id, forward)? {
            if let Some(file) = self.catalog.verify(next)? {
                return self.present(next, &file, VisitKind::Queue);
            }
            self.withdraw_offline_sources()?;
        }
        Ok(())
    }

    fn advance(&mut self, unvisited: bool) -> Result<()> {
        if self.advance_copy()? {
            return Ok(());
        }
        while let Some(token) =
            self.catalog
                .next_candidate(self.state.sort, self.pass, unvisited)?
        {
            if let Some(file) = self.catalog.verify(token)? {
                self.present(token, &file, VisitKind::Queue)?;
                return Ok(());
            }
            self.withdraw_offline_sources()?;
        }
        if !unvisited && !self.state.scanning {
            self.pass = None;
        }
        Ok(())
    }

    fn present(&mut self, token: Token, file: &Observation, kind: VisitKind) -> Result<()> {
        self.catalog.visit(token)?;
        let details = self.catalog.details(token)?;
        self.position = if let Some(index) = self
            .history
            .iter()
            .rposition(|old| old.token.id == token.id && old.token.revision == token.revision)
        {
            index
        } else {
            self.history.push(Visit { token, copy: false });
            self.history.len() - 1
        };
        // Copy history survives Undo. Permission to leave the queue
        // belongs only to the current explicit visit.
        self.history[self.position].copy |= kind == VisitKind::Copy;
        self.explicit_preview = kind != VisitKind::Queue;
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
    /// Offer ancestors up to the outermost indexed root on this
    /// drive. A removed root still permits the immediate parent.
    pub fn kept_folders<'a>(&'a self, row: &'a Saved) -> impl Iterator<Item = &'a Path> {
        let path = &row.file.path;
        let root = self
            .sources
            .iter()
            .map(|(source, _)| source)
            .filter(|source| {
                !source.exclude
                    && source.volume == row.file.volume
                    && path.starts_with(&source.path)
            })
            .map(|source| source.path.as_path())
            .min_by_key(|path| path.components().count())
            .or_else(|| path.parent());
        path.ancestors()
            .skip(1)
            .take_while(move |folder| root.is_some_and(|root| folder.starts_with(root)))
    }

    pub fn preview(&self) -> Option<(i64, i64, &std::path::Path)> {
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
        if self.filters.duplicates_only && self.hashing.completed < self.hashing.total {
            if self.hashing.paused {
                return "No matches · Duplicate checks paused".into();
            }
            if self.hashing.active {
                return "Looking for duplicates…".into();
            }
            return "No matches · Duplicate checks incomplete".into();
        }
        if self.filters != ReviewFilters::default() {
            return "No files left matching these filters".into();
        }
        format!(
            "Review complete   ·   {} kept   ·   {} deleted",
            self.kept, self.rejected
        )
    }
}
