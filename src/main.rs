//! Run `just run` for the library or pass files for a temporary review.

mod catalog;
mod controls;
mod copies;
mod desktop;
mod external;
mod fingerprint;
mod folder_decision;
mod folders;
mod identity;
mod library;
mod player;
mod review;
mod review_button;
mod scan;
#[cfg(test)]
mod test_support;
mod trash;

use std::path::{Path, PathBuf};
use std::time::Duration;

use eframe::egui::{self, Align2, Button, Color32, FontId, Key, Rect, ViewportCommand, pos2, vec2};

use desktop::LibraryUi;
use external::{Action as FileAction, Launcher};
use library::{Command, Library, Page};
use player::{Playback, Player, PreviewId, State};
use review::{Decision, Review};

const DETAILS_HEIGHT: f32 = 18.0;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let paths = std::env::args_os()
        .skip(1)
        .map(std::path::absolute)
        .collect::<Result<Vec<PathBuf>, _>>()?;
    let engine = player::engine()?;
    let mpv = &engine;
    let options = eframe::NativeOptions {
        renderer: eframe::Renderer::Glow,
        // Leave room for both control rows. Keep this window size
        // independent of the source dimensions, even for 4K video.
        viewport: egui::ViewportBuilder::default()
            .with_min_inner_size([430.0, 360.0])
            .with_inner_size([900.0, 680.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Plum",
        options,
        Box::new(move |creation| {
            desktop::configure(&creation.egui_ctx);
            let review = if paths.is_empty() {
                Session::Library(Box::new(Library::start(creation.egui_ctx.clone())))
            } else {
                Session::Files(Review::new(paths))
            };
            let mut player = Player::new(mpv, creation)?;
            player.open(review.preview());
            Ok(Box::new(PlayerApp {
                review,
                player,
                launcher: Launcher::new(),
                grid: folders::Grid::default(),
                buttons: review_button::Buttons::new(&creation.egui_ctx),
                transport: controls::Panel::default(),
                held_key: None,
                requested_fullscreen: None,
                fullscreen_ready_at: 0.0,
            }))
        }),
    )?;
    Ok(())
}

struct PlayerApp<'a> {
    review: Session,
    player: Player<'a>,
    launcher: Launcher,
    grid: folders::Grid,
    buttons: review_button::Buttons,
    transport: controls::Panel,
    held_key: Option<HeldKey>,
    requested_fullscreen: Option<bool>,
    fullscreen_ready_at: f64,
}

enum Session {
    Files(Review),
    Library(Box<Library>),
}

impl Session {
    fn preview(&self) -> Option<(PreviewId, &Path)> {
        match self {
            Self::Files(review) => Some((
                PreviewId::Argument(review.current_index()?),
                review.current()?,
            )),
            Self::Library(library) => library_preview(&library.state),
        }
    }

    fn current(&self) -> Option<&Path> {
        self.preview().map(|(_, path)| path)
    }

    fn can_undo(&self) -> bool {
        match self {
            Self::Files(review) => review.can_undo(),
            Self::Library(library) => library.state.undo.is_some(),
        }
    }

    fn status(&self) -> String {
        let (decision, position, remaining, skipped) = match self {
            Self::Files(review) => (
                review.current_decision(),
                review.queue_position(),
                review.remaining(),
                review.skipped(),
            ),
            Self::Library(library) => {
                let state = &library.state;
                (
                    state
                        .current
                        .as_ref()
                        .and_then(|item| item.token.decision()),
                    state.queue_position,
                    state.remaining,
                    state.skipped,
                )
            }
        };
        let label = match decision {
            Some(Decision::Keep) => "Kept",
            Some(Decision::Delete) => "Deleted",
            Some(Decision::Skip) => "Skipped",
            None if matches!(self, Self::Library(_)) => "Files stay on disk",
            None => "No files changed",
        };
        let preview = if matches!(self, Self::Files(_)) {
            "Preview only   ·   "
        } else {
            ""
        };
        let progress = match position {
            Some(rank) => format!("{rank} of {remaining}"),
            None => format!("{remaining} remaining"),
        };
        if let Self::Library(library) = self {
            let size = catalog::format_size(library.state.remaining_bytes);
            return format!("{label} · {progress} · {size} left · {skipped} skipped");
        }
        format!("{preview}{label}   ·   {progress}   ·   {skipped} skipped")
    }

    fn apply(&mut self, action: Action) -> bool {
        match self {
            Self::Library(library) => {
                let target = if matches!(action, Action::Undo) {
                    library.state.undo
                } else {
                    library.state.current.as_ref().map(|item| item.token)
                };
                if let Action::DecideFolder(decision) = action {
                    if let Some(origin) = target {
                        library.send(Command::PrepareFolder(origin, decision, false));
                    }
                } else {
                    library.send(Command::Review(action, target));
                }
                false
            }
            Self::Files(review) => match action {
                Action::Decide(decision) => review.decide(decision),
                Action::DecideFolder(_) => false,
                Action::Next => review.next(),
                Action::First => review.jump_first(),
                Action::Random => review.jump_random(),
                Action::Previous => review.previous(),
                Action::Undo => review.undo(),
                Action::ReviewSkipped => {
                    review.review_skipped();
                    true
                }
                _ => unreachable!("Playback and window commands do not change the review"),
            },
        }
    }
}

fn library_preview(state: &library::Snapshot) -> Option<(PreviewId, &Path)> {
    let (id, revision, path) = state.preview()?;
    Some((PreviewId::Library { id, revision }, path))
}

#[derive(Clone, Copy)]
enum Action {
    Decide(Decision),
    DecideFolder(Decision),
    Next,
    First,
    Random,
    Previous,
    Undo,
    ReviewSkipped,
    Playback(Playback),
    External(FileAction),
    Fullscreen(bool),
}

struct HeldKey {
    key: Key,
    modifiers: egui::Modifiers,
    action: Action,
    next: f64,
}

impl eframe::App for PlayerApp<'_> {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // PERF: A hidden window can stop drawing mid-seek, so
        // `ui` may never clear the reader's wait for playback.
        if let Session::Library(library) = &self.review
            && should_release_playback_priority(ctx)
        {
            library.set_playback_busy(false);
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if let Session::Library(library) = &self.review {
            let position = library.state.current.as_ref().and_then(|item| {
                let id = PreviewId::Library {
                    id: item.token.id,
                    revision: item.token.revision,
                };
                self.player
                    .committed_position(id)
                    .map(|seconds| (item.token, seconds))
            });
            // Closing during startup must not overwrite the saved
            // level with the engine default.
            let volume = library
                .state
                .initial_volume
                .and_then(|_| self.player.number("volume"));
            library.shutdown(position, volume);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        self.launcher.poll();
        let popup = egui::Popup::is_any_open(ui.ctx());
        let mut copies_open = copies::is_open(ui.ctx());
        let mut blocking = folders::filters_open(ui.ctx());
        let Some((bounds, busy)) = self.review_area(ui) else {
            self.held_key = None;
            if !popup && ui.input(|input| input.key_pressed(Key::Escape)) {
                self.requested_fullscreen = Some(false);
            }
            if let Session::Library(library) = &self.review {
                library.set_playback_busy(false);
            }
            self.update_fullscreen(ui.ctx());
            return;
        };
        blocking |= folders::filters_open(ui.ctx())
            || matches!(&self.review, Session::Library(library) if library.state.folder_decision.is_some());
        let busy = busy || blocking;
        let loading = self.player.state.loading();
        let waiting = loading || busy;
        let fullscreen = self
            .requested_fullscreen
            .unwrap_or_else(|| ui.input(|input| input.viewport().fullscreen.unwrap_or(false)));
        let menu = popup || copies_open || blocking;
        let mut action = self.keyboard(ui, fullscreen, menu, busy);
        let mut copy_command = None;
        if let Some((id, path)) = self.review.preview() {
            let enabled = !busy && !self.launcher.pending() && !copies_open;
            let revision = match id {
                PreviewId::Library { id, revision } => Some((id, revision)),
                PreviewId::Argument(_) => None,
            };
            let (mut viewport, file_action) = show_path(ui, bounds, path, revision, enabled);
            if let Some(selected) = file_action {
                action = Some(Action::External(selected));
            } else if egui::Popup::is_any_open(ui.ctx()) {
                action = None;
            }
            if let Session::Library(library) = &self.review {
                viewport.max.y -= DETAILS_HEIGHT;
                copy_command = copies::show(ui, viewport, &library.state, busy, &mut self.launcher);
                copies_open |= copies::is_open(ui.ctx());
                if copies_open || copy_command.is_some() {
                    action = None;
                }
            }
            ui.painter().rect_filled(viewport, 0, Color32::BLACK);
            self.player.draw(ui, frame, viewport);
            match &self.player.state {
                State::Image => {
                    let idle = enabled && !waiting && !popup && !egui::Popup::is_any_open(ui.ctx());
                    self.player.image_controls(ui, viewport, idle);
                }
                State::Video => {
                    let controls = controls::show(
                        ui,
                        viewport,
                        &mut self.player,
                        fullscreen,
                        &mut self.transport,
                    );
                    if !waiting && !copies_open {
                        action = controls.or(action);
                    }
                }
                State::Failed(reason) => {
                    let mut failure = ui.new_child(
                        egui::UiBuilder::new()
                            .id_salt(("failed", path, revision))
                            .max_rect(viewport),
                    );
                    if let Some(selected) =
                        failed_preview(&mut failure, reason, enabled && !copies_open)
                    {
                        action = Some(Action::External(selected));
                    }
                }
                State::WaitingForStart(_) | State::Loading(_) => message(ui, viewport, "Loading…"),
                State::Idle => {}
            }
        } else {
            self.finished(ui, bounds, &mut action);
        }

        self.review_actions(ui, bounds, waiting, copies_open || blocking, &mut action);
        if loading && !self.player.state.loading() {
            ui.ctx().request_repaint();
        }
        if !blocking
            && let Some(command) = copy_command
            && let Session::Library(library) = &mut self.review
        {
            library.send(command);
        }
        // Dismissing a popup over a control must never activate it.
        if !blocking && let Some(action) = action {
            self.apply(ui.ctx(), action);
        }
        if let Session::Library(library) = &self.review {
            library.set_playback_busy(self.player.loading_or_seeking());
        }
        self.update_fullscreen(ui.ctx());
    }
}

fn should_release_playback_priority(ctx: &egui::Context) -> bool {
    ctx.input(|input| input.viewport().visible() == Some(false))
}

impl PlayerApp<'_> {
    fn review_area(&mut self, ui: &mut egui::Ui) -> Option<(Rect, bool)> {
        let mut bounds = ui.max_rect();
        ui.painter()
            .rect_filled(bounds, 0, Color32::from_rgb(25, 25, 29));
        let Session::Library(library) = &mut self.review else {
            if let Some(error) = &self.launcher.error {
                let mut header = ui.new_child(egui::UiBuilder::new().max_rect(bounds.shrink(12.0)));
                if folders::show_error(&mut header, error, false) {
                    self.launcher.error = None;
                }
                bounds.min.y = header.min_rect().bottom() + 12.0;
            }
            return Some((bounds, false));
        };
        let sound_enabled = library.state.sound_enabled;
        let starting = library.state.initial_volume.is_none();
        let (changed, resume) = library.poll();
        if starting
            && let Some(level) = library.state.initial_volume
            && let Err(error) = self.player.restore_volume(level)
        {
            eprintln!("Could not restore volume: {error}");
        }
        if let Some(enabled) = library.state.sound_enabled
            && sound_enabled != Some(enabled)
            && let Err(error) = self.player.set_sound_enabled(enabled)
        {
            eprintln!("Could not restore sound: {error}");
        }
        if let Some((token, seconds)) = resume {
            self.player.restore_playhead(
                PreviewId::Library {
                    id: token.id,
                    revision: token.revision,
                },
                seconds,
            );
        }
        if changed {
            copies::close(ui.ctx());
            let preview = library_preview(&library.state);
            library.set_playback_busy(preview.is_some());
            self.player.open(preview);
        }
        if library.failed {
            ui.label(
                library
                    .state
                    .error
                    .as_deref()
                    .unwrap_or("Cannot open the library."),
            );
            if ui.button("Retry").clicked() {
                // A failed worker may still have owned a file request.
                self.launcher = Launcher::new();
                self.player.reset_session();
                **library = Library::start(ui.ctx().clone());
            }
            return None;
        }
        let (area, command) = folders::show(
            ui,
            &library.state,
            library.busy() || library.state.folder_decision.is_some(),
            &mut self.launcher,
            &mut self.grid,
        );
        let command = if let Some(prepared) = &library.state.folder_decision {
            folder_decision::show(ui, prepared, library.busy())
        } else {
            command
        };
        if let Some(command) = command {
            library.send(command);
        }
        Some((area?, library.busy()))
    }

    fn keyboard(
        &mut self,
        ui: &egui::Ui,
        fullscreen: bool,
        menu: bool,
        busy: bool,
    ) -> Option<Action> {
        // A key that dismisses a menu must not also act on the preview.
        if menu || egui::Popup::is_any_open(ui.ctx()) {
            self.held_key = None;
            return None;
        }
        let pressed = review_shortcut(ui, fullscreen, self.player.state.loading(), busy);
        repeat_shortcut(
            ui,
            &mut self.held_key,
            pressed,
            busy || self.player.loading_or_seeking(),
        )
    }

    fn apply(&mut self, context: &egui::Context, action: Action) {
        let changed = match action {
            Action::Playback(command) => {
                if matches!(self.player.state, State::Video) {
                    if matches!(
                        command,
                        Playback::Seek(_) | Playback::Jump(_) | Playback::Preview(_)
                    ) && let Session::Library(library) = &self.review
                    {
                        library.set_playback_busy(true);
                    }
                    if let Err(error) = self.player.control(command) {
                        eprintln!("Could not change playback: {error}");
                    } else if matches!(command, Playback::Mute | Playback::Volume(_))
                        && let Session::Library(library) = &mut self.review
                    {
                        // A volume drag also unmutes. Persist only the
                        // transition, never each slider movement.
                        let enabled = !self.player.muted();
                        if library.state.sound_enabled != Some(enabled) {
                            library.send(Command::Sound(enabled));
                        }
                    }
                }
                false
            }
            Action::Fullscreen(fullscreen) => {
                self.requested_fullscreen = Some(fullscreen);
                false
            }
            Action::External(action) => {
                self.external_action(context, action);
                false
            }
            _ => self.review.apply(action),
        };
        if changed {
            self.player.open(self.review.preview());
        }
        context.request_repaint();
    }

    fn external_action(&mut self, context: &egui::Context, action: FileAction) {
        let Some(path) = self.review.current() else {
            return;
        };
        let Some(request) = self.launcher.request(context, action, path) else {
            return;
        };
        if action == FileAction::Open
            && let Err(error) = self.player.pause_for_external()
        {
            request.reject(error);
            return;
        }
        match &mut self.review {
            Session::Files(_) => request.start(None),
            Session::Library(library) => {
                let item = library
                    .state
                    .current
                    .as_ref()
                    .expect("The preview has a path");
                library.send(Command::External {
                    page: Page::Review,
                    token: item.token,
                    request,
                });
            }
        }
    }

    fn update_fullscreen(&mut self, context: &egui::Context) {
        let Some(requested) = self.requested_fullscreen else {
            return;
        };
        let (now, current) = context.input(|i| (i.time, i.viewport().fullscreen));
        if now < self.fullscreen_ready_at {
            context.request_repaint_after(Duration::from_secs_f64(self.fullscreen_ready_at - now));
            return;
        }
        self.requested_fullscreen = None;
        if current != Some(requested) {
            context.send_viewport_cmd(ViewportCommand::Fullscreen(requested));
            if cfg!(target_os = "macos") {
                // AppKit can drop an exit during the Space animation.
                // Allow 800 ms for it before sending another change.
                self.fullscreen_ready_at = now + 0.8;
            }
        }
    }

    fn review_actions(
        &self,
        ui: &mut egui::Ui,
        bounds: Rect,
        waiting: bool,
        modal: bool,
        action: &mut Option<Action>,
    ) {
        let brief = desktop::short_wait(ui, egui::Id::unique("review wait"), waiting && !modal);
        ui.add_enabled_ui(!waiting && !modal, |ui| {
            if brief {
                ui.set_opacity(1.0);
            }
            self.actions(ui, bounds, action, brief || ui.is_enabled());
        });
    }

    fn actions(
        &self,
        ui: &mut egui::Ui,
        bounds: Rect,
        action: &mut Option<Action>,
        available: bool,
    ) {
        let center = pos2(bounds.center().x, bounds.bottom() - 49.0);
        let width = ((bounds.width() - 54.0) / 4.0).min(118.0);
        for (offset, label, command) in [
            (-1.5, "Keep    K", Action::Decide(Decision::Keep)),
            (-0.5, "Skip    S", Action::Decide(Decision::Skip)),
            (0.5, "Delete    D", Action::Decide(Decision::Delete)),
            (1.5, "Undo    U", Action::Undo),
        ] {
            if self.review.current().is_none() && !matches!(command, Action::Undo) {
                continue;
            }
            let offset = if self.review.current().is_some() {
                offset
            } else {
                0.0
            };
            let rect = Rect::from_center_size(
                center + vec2(offset * (width + 8.0), 0.0),
                vec2(width, 32.0),
            );
            let enabled = available && (!matches!(command, Action::Undo) || self.review.can_undo());
            let response = self.buttons.show(ui, rect, label, command, enabled);
            if let Some(clicked) = button_action(&response, command) {
                *action = Some(clicked);
            }
            if matches!(command, Action::Decide(_)) && matches!(self.review, Session::Library(_)) {
                response.on_hover_text(if cfg!(target_os = "macos") {
                    "Option-click or hold Option with the shortcut to review the whole folder."
                } else {
                    "Alt-click or hold Alt with the shortcut to review the whole folder."
                });
            }
        }
        let status = ui.painter().layout(
            self.review.status(),
            FontId::proportional(12.0),
            desktop::SECONDARY,
            bounds.width() - 12.0,
        );
        let rect = Align2::CENTER_CENTER.anchor_size(center + vec2(0.0, 32.0), status.size());
        ui.painter().galley(rect.min, status, desktop::SECONDARY);
    }

    fn finished(&self, ui: &mut egui::Ui, bounds: Rect, action: &mut Option<Action>) {
        let (text, show_skips) = match &self.review {
            Session::Files(review) => (
                format!(
                    "{} kept   ·   {} deleted   ·   {} skipped",
                    review.kept(),
                    review.rejected(),
                    review.skipped()
                ),
                review.skipped() > 0,
            ),
            Session::Library(library) => (
                library.state.summary(),
                library.state.skipped > 0 && !library.state.scanning && !library.busy(),
            ),
        };
        message(ui, bounds, &text);
        if show_skips {
            let rect = Rect::from_center_size(bounds.center() + vec2(0.0, 44.0), vec2(180.0, 32.0));
            if ui
                .place(rect, Button::new("Review skipped files"))
                .clicked()
            {
                *action = Some(Action::ReviewSkipped);
            }
        }
    }
}

/// Show the path above the actions and return the space for media.
fn show_path(
    ui: &mut egui::Ui,
    bounds: Rect,
    path: &Path,
    revision: Option<(i64, i64)>,
    enabled: bool,
) -> (Rect, Option<FileAction>) {
    // Anchor the menu to the last line even when the path scrolls.
    let menu_rect = Rect::from_min_max(
        pos2(bounds.left() + 20.0, bounds.bottom() - 94.0),
        pos2(bounds.right() - 20.0, bounds.bottom() - 70.0),
    );
    let mut menu = ui.new_child(
        egui::UiBuilder::new()
            .id_salt(("file", path, revision))
            .max_rect(menu_rect)
            .layout(egui::Layout::right_to_left(egui::Align::Center)),
    );
    let (button, action) = file_menu(&mut menu, enabled, true);
    let width = button.rect.left() - menu_rect.left() - 8.0;
    let text = ui.painter().layout(
        path.display().to_string(),
        FontId::proportional(15.0),
        Color32::WHITE,
        width,
    );
    // Reserve room for the actions and limit deep paths to a quarter
    // of the window so the video and its controls stay visible.
    // At minimum size a wrapped library header can reduce this
    // further. Allow 86 points for actions and 108 for the transport.
    let available = bounds.height() - 86.0 - DETAILS_HEIGHT - 108.0;
    let height = text
        .size()
        .y
        .min(bounds.height() * 0.25)
        .min(available.max(18.0));
    let mut viewport = bounds;
    viewport.max.y -= 86.0 + height;
    let origin = viewport.left_bottom() + vec2(20.0, 13.0);
    if height < text.size().y {
        let rect = Rect::from_min_size(origin, vec2(width, height));
        let mut area = ui.new_child(egui::UiBuilder::new().max_rect(rect));
        egui::ScrollArea::vertical()
            .id_salt(path)
            .min_scrolled_height(0.0)
            .stick_to_bottom(true)
            .show(&mut area, |ui| ui.label(text));
    } else {
        ui.painter().galley(origin, text, Color32::WHITE);
    }
    (viewport, action)
}

fn file_menu(
    ui: &mut egui::Ui,
    enabled: bool,
    shortcuts: bool,
) -> (egui::Response, Option<FileAction>) {
    let mut selected = None;
    let button = menu_button(
        ui,
        enabled,
        ("File", desktop::chevron(Color32::WHITE)),
        |ui| {
            selected = file_actions(ui, shortcuts);
        },
    );
    (button, selected)
}

fn file_actions(ui: &mut egui::Ui, shortcuts: bool) -> Option<FileAction> {
    let mut selected = None;
    for action in [FileAction::Open, FileAction::Reveal] {
        if ui.add(file_button(ui, action, shortcuts)).clicked() {
            ui.close();
            selected = Some(action);
        }
    }
    selected
}

fn menu_button<'a>(
    ui: &mut egui::Ui,
    enabled: bool,
    label: impl egui::IntoAtoms<'a>,
    contents: impl FnOnce(&mut egui::Ui),
) -> egui::Response {
    // Let the parent wrap the entire button. A child scope starts
    // in the remaining space and cannot wrap to the next full row.
    ui.add_ready(!enabled, true, |ui: &mut egui::Ui| {
        ui.menu_button(label, |ui| {
            // A popup can outlive its enabled parent.
            if !enabled {
                ui.disable();
            }
            contents(ui);
        })
        .response
    })
}

fn failed_preview(ui: &mut egui::Ui, reason: &str, enabled: bool) -> Option<FileAction> {
    let center = ui.max_rect().center();
    let text = ui.painter().layout(
        format!("Cannot preview this file · {reason}"),
        FontId::proportional(15.0),
        Color32::WHITE,
        ui.max_rect().width() - 32.0,
    );
    ui.painter().galley(
        center - vec2(text.size().x / 2.0, text.size().y + 4.0),
        text,
        Color32::WHITE,
    );
    if !enabled {
        ui.block_input();
    }
    for (offset, action) in [(-76.0, FileAction::Open), (76.0, FileAction::Reveal)] {
        let rect = Rect::from_center_size(center + vec2(offset, 23.0), vec2(144.0, 30.0));
        if ui.place(rect, file_button(ui, action, false)).clicked() {
            return Some(action);
        }
    }
    None
}

fn file_button(ui: &egui::Ui, action: FileAction, shortcuts: bool) -> Button<'static> {
    let button = Button::new(action.label());
    if !shortcuts {
        return button;
    }
    let (modifiers, key) = match action {
        FileAction::Open => (egui::Modifiers::COMMAND, Key::O),
        FileAction::Reveal => (egui::Modifiers::COMMAND | egui::Modifiers::SHIFT, Key::R),
    };
    button.shortcut_text(
        ui.ctx()
            .format_shortcut(&egui::KeyboardShortcut::new(modifiers, key)),
    )
}

fn message(ui: &egui::Ui, bounds: Rect, text: &str) {
    ui.painter().text(
        bounds.center(),
        Align2::CENTER_CENTER,
        text,
        FontId::proportional(16.0),
        Color32::WHITE,
    );
}

fn button_action(response: &egui::Response, command: Action) -> Option<Action> {
    if !response.clicked() {
        return None;
    }
    let Action::Decide(decision) = command else {
        return Some(command);
    };
    // Option can be released in the same frame as the click. Use
    // the click's own modifiers before falling back to keyboard input.
    let modifiers = response.ctx.input(|input| {
        input
            .events
            .iter()
            .rev()
            .find_map(|event| match event {
                egui::Event::PointerButton {
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers,
                    ..
                } => Some(*modifiers),
                _ => None,
            })
            .unwrap_or(input.modifiers)
    });
    Some(if modifiers == egui::Modifiers::ALT {
        Action::DecideFolder(decision)
    } else {
        command
    })
}

fn review_shortcut(ui: &egui::Ui, fullscreen: bool, loading: bool, busy: bool) -> Option<Action> {
    if egui::Popup::is_any_open(ui.ctx()) {
        return None;
    }
    let action = ui.input(|input| keyboard_action(&input.events, fullscreen, loading || busy))?;
    match action {
        Action::Playback(_) if ui.ctx().egui_wants_keyboard_input() => None,
        Action::External(_) if busy => None,
        _ => Some(action),
    }
}

fn repeat_shortcut(
    ui: &egui::Ui,
    held: &mut Option<HeldKey>,
    pressed: Option<Action>,
    busy: bool,
) -> Option<Action> {
    let (now, modifiers, focused) = ui.input(|input| (input.time, input.modifiers, input.focused));
    if !focused || ui.ctx().egui_wants_keyboard_input() {
        *held = None;
        return pressed;
    }
    if let Some(action) = pressed {
        *held = None;
        let key = match action {
            Action::Next | Action::Previous => Key::N,
            Action::Playback(Playback::NextFrame | Playback::PreviousFrame) => Key::E,
            Action::Playback(Playback::Seek(seconds)) if seconds < 0 => Key::ArrowLeft,
            Action::Playback(Playback::Seek(_)) => Key::ArrowRight,
            _ => return pressed,
        };
        // Leave time for a single tap before repeating.
        *held = Some(HeldKey {
            key,
            modifiers,
            action,
            next: now + 0.4,
        });
    }
    let current = held.as_mut()?;
    if current.modifiers != modifiers || !ui.input(|input| input.key_down(current.key)) {
        *held = None;
        return pressed;
    }
    let mut result = pressed;
    if now >= current.next {
        // File changes need more reading time than frame steps or
        // seeks. Drop missed ticks so slow loads never cause a burst.
        current.next = now
            + if current.key == Key::N {
                1.0 / 3.0
            } else {
                0.2
            };
        if !busy {
            result = Some(current.action);
        }
    }
    ui.ctx()
        .request_repaint_after(Duration::from_secs_f64(current.next - now));
    result
}

fn keyboard_action(events: &[egui::Event], mut fullscreen: bool, loading: bool) -> Option<Action> {
    let mut action = None;
    for event in events {
        let Some(command) = shortcut(event, fullscreen) else {
            continue;
        };
        // A decision during loading still belongs to the old frame.
        // Window commands are independent of the file being decoded.
        if let Action::Fullscreen(requested) = command {
            fullscreen = requested;
            action = Some(command);
        } else if (!loading || matches!(command, Action::External(_))) && action.is_none() {
            action = Some(command);
        }
    }
    action
}

fn shortcut(event: &egui::Event, fullscreen: bool) -> Option<Action> {
    let egui::Event::Key {
        key,
        pressed: true,
        repeat: false,
        modifiers,
        ..
    } = event
    else {
        return None;
    };
    if modifiers.alt && *modifiers != egui::Modifiers::ALT {
        return None;
    }
    if modifiers.command || modifiers.ctrl || modifiers.mac_cmd {
        return match (*key, modifiers.shift) {
            (Key::Z, false) => Some(Action::Undo),
            (Key::O, false) => Some(Action::External(FileAction::Open)),
            (Key::R, true) => Some(Action::External(FileAction::Reveal)),
            _ => None,
        };
    }
    let decide = if modifiers.alt {
        Action::DecideFolder
    } else {
        Action::Decide
    };
    let step = if modifiers.shift { 30 } else { 5 };
    Some(match key {
        Key::K => decide(Decision::Keep),
        Key::D => decide(Decision::Delete),
        Key::S => decide(Decision::Skip),
        _ if modifiers.alt => return None,
        Key::N if modifiers.shift => Action::Previous,
        Key::N => Action::Next,
        Key::Home if !modifiers.shift => Action::First,
        Key::R if !modifiers.shift => Action::Random,
        Key::U => Action::Undo,
        Key::F => Action::Fullscreen(!fullscreen),
        Key::Escape => Action::Fullscreen(false),
        Key::M => Action::Playback(Playback::Mute),
        Key::E if modifiers.shift => Action::Playback(Playback::PreviousFrame),
        Key::E => Action::Playback(Playback::NextFrame),
        Key::Space => Action::Playback(Playback::Toggle),
        Key::ArrowLeft => Action::Playback(Playback::Seek(-step)),
        Key::ArrowRight => Action::Playback(Playback::Seek(step)),
        digit => Action::Playback(Playback::Jump(
            f64::from(digit.name().parse::<u8>().ok()?) * 10.0,
        )),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::click_widgets;
    use egui::{Event, Modifiers};

    #[test]
    fn playback_priority_survives_losing_focus_until_the_window_is_hidden() {
        let context = egui::Context::default();
        let mut input = egui::RawInput {
            focused: false,
            ..egui::RawInput::default()
        };
        for (occluded, minimized, release) in [
            (None, None, false),
            (Some(false), Some(false), false),
            (Some(true), None, true),
            (None, Some(true), true),
        ] {
            let viewport = input.viewports.get_mut(&input.viewport_id).unwrap();
            viewport.focused = Some(false);
            viewport.occluded = occluded;
            viewport.minimized = minimized;
            let _ = context.run_logic(&input, |ctx| {
                assert_eq!(should_release_playback_priority(ctx), release);
            });
        }
    }

    #[test]
    fn temporary_status_uses_pending_rank_and_shows_skips_separately() {
        let mut session = Session::Files(Review::new(vec![
            "a.jpg".into(),
            "b.jpg".into(),
            "c.jpg".into(),
        ]));
        assert!(session.status().contains("1 of 3"));
        session.apply(Action::Next);
        assert!(session.status().contains("2 of 3"));
        session.apply(Action::Decide(Decision::Skip));
        assert!(session.status().contains("2 of 2"));
        assert!(session.status().contains("1 skipped"));
        session.apply(Action::Previous);
        assert!(!session.status().contains(" of "));
        session.apply(Action::Undo);
        assert!(session.status().contains("2 of 3"));
        assert!(session.status().contains("0 skipped"));
    }

    #[test]
    fn temporary_navigation_and_undo_return_to_the_same_playhead() {
        let mut session = Session::Files(Review::new(vec!["same.mp4".into(), "same.mp4".into()]));
        let first = session.preview().unwrap().0;
        assert!(session.apply(Action::Next));
        assert_ne!(session.preview().unwrap().0, first);
        assert!(session.apply(Action::Previous));
        assert_eq!(session.preview().unwrap().0, first);
        assert!(session.apply(Action::Decide(Decision::Keep)));
        assert!(session.apply(Action::Undo));
        assert_eq!(session.preview().unwrap().0, first);
    }

    #[test]
    fn temporary_random_preserves_the_neighbors_and_undo_target() {
        let mut session = Session::Files(Review::new(vec![
            "a.jpg".into(),
            "same.mp4".into(),
            "same.mp4".into(),
        ]));
        let first = session.preview().unwrap().0;
        assert!(session.apply(Action::Decide(Decision::Keep)));
        let second = session.preview().unwrap().0;
        assert!(session.apply(Action::Random));
        assert_ne!(session.preview().unwrap().0, second);
        assert!(!session.apply(Action::Next));
        assert!(session.apply(Action::Previous));
        assert_eq!(session.preview().unwrap().0, second);
        assert!(session.apply(Action::Undo));
        assert_eq!(session.preview().unwrap().0, first);
    }

    #[test]
    fn file_menu_offers_both_actions_at_minimum_and_default_widths() {
        for size in [vec2(430.0, 360.0), vec2(900.0, 680.0)] {
            for (action, modifiers, key) in [
                (FileAction::Open, Modifiers::COMMAND, Key::O),
                (
                    FileAction::Reveal,
                    Modifiers::COMMAND | Modifiers::SHIFT,
                    Key::R,
                ),
            ] {
                let shortcut = egui::Context::default()
                    .format_shortcut(&egui::KeyboardShortcut::new(modifiers, key));
                let label = format!("{} {shortcut}", action.label());
                let selected = click_widgets(size, &["File", &label], |ui| {
                    show_path(ui, ui.max_rect(), Path::new("Album/clip.mp4"), None, true).1
                });
                assert_eq!(selected, Some(action));
            }
        }
    }

    #[test]
    fn file_menu_leaves_the_full_path_readable_in_a_narrow_window() {
        let path = Path::new("/Photos d'été/Trip/Day one/Camera/-Long filename (1).jpg");
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(430.0, 360.0))),
            ..egui::RawInput::default()
        };
        let frame = egui::Context::default().run_ui(input, |ui| {
            show_path(ui, ui.max_rect(), path, None, true);
        });
        let text_bounds = |label: &str| {
            frame
                .shapes
                .iter()
                .find_map(|clipped| {
                    if let egui::Shape::Text(text) = &clipped.shape
                        && text.galley.text() == label
                    {
                        return Some(Rect::from_min_size(text.pos, text.galley.size()));
                    }
                    None
                })
                .unwrap()
        };
        let file = text_bounds(path.to_str().unwrap());
        let menu = text_bounds("File");
        assert!(file.right() < menu.left());
        assert!(menu.right() <= 430.0);
        assert!(file.bottom() < 360.0 - 65.0);
        frame.drop_without_applying_deltas();
    }

    #[test]
    fn a_failed_preview_offers_both_actions_directly() {
        for action in [FileAction::Open, FileAction::Reveal] {
            let selected = click_widgets(vec2(430.0, 108.0), &[action.label()], |ui| {
                failed_preview(ui, "Unsupported or damaged media", true)
            });
            assert_eq!(selected, Some(action));
        }
    }

    #[test]
    fn file_shortcuts_work_during_loading_and_ignore_repeats() {
        for command in [Modifiers::COMMAND, Modifiers::CTRL, Modifiers::MAC_CMD] {
            for (key, modifiers, expected) in [
                (Key::O, command, FileAction::Open),
                (Key::R, command | Modifiers::SHIFT, FileAction::Reveal),
            ] {
                let mut event = press(key, modifiers);
                assert!(matches!(
                    keyboard_action(std::slice::from_ref(&event), false, true),
                    Some(Action::External(action)) if action == expected
                ));
                if let Event::Key { repeat, .. } = &mut event {
                    *repeat = true;
                }
                assert!(shortcut(&event, false).is_none());
            }
            assert!(shortcut(&press(Key::R, command), false).is_none());
            assert!(shortcut(&press(Key::O, command | Modifiers::SHIFT), false).is_none());
        }
    }

    #[test]
    fn a_popup_or_pending_write_owns_the_open_shortcut() {
        let input = egui::RawInput {
            events: vec![press(Key::O, Modifiers::COMMAND)],
            ..egui::RawInput::default()
        };
        egui::Context::default()
            .run_ui(input, |ui| {
                assert!(matches!(
                    review_shortcut(ui, false, false, false),
                    Some(Action::External(FileAction::Open))
                ));
                assert!(review_shortcut(ui, false, false, true).is_none());
                egui::Popup::open_id(ui.ctx(), egui::Id::unique("menu"));
                assert!(review_shortcut(ui, false, false, false).is_none());
            })
            .drop_without_applying_deltas();
    }

    #[test]
    fn typing_in_filters_cannot_decide_a_file_or_seek() {
        let state = library::Snapshot {
            page: Page::Review,
            ..library::Snapshot::default()
        };
        let open = click_widgets(vec2(430.0, 360.0), &["Filters"], |ui| {
            folders::show(
                ui,
                &state,
                false,
                &mut Launcher::new(),
                &mut folders::Grid::default(),
            );
            if !folders::filters_open(ui.ctx()) {
                return None;
            }
            for key in [Key::D, Key::N, Key::U, Key::Num5, Key::Space] {
                ui.input_mut(|input| input.events = vec![press(key, Modifiers::NONE)]);
                assert!(review_shortcut(ui, false, false, false).is_none());
            }
            Some(())
        });
        assert!(open.is_some());
    }

    #[test]
    fn home_only_jumps_during_an_active_review() {
        let home = [press(Key::Home, Modifiers::NONE)];
        assert!(matches!(
            keyboard_action(&home, false, false),
            Some(Action::First)
        ));
        assert!(keyboard_action(&home, false, true).is_none());
        assert!(shortcut(&press(Key::Home, Modifiers::COMMAND), false).is_none());
    }

    #[test]
    fn shift_reverses_navigation() {
        assert!(matches!(
            shortcut(&press(Key::N, Modifiers::NONE), false),
            Some(Action::Next)
        ));
        assert!(matches!(
            shortcut(&press(Key::N, Modifiers::SHIFT), false),
            Some(Action::Previous)
        ));
        assert!(matches!(
            shortcut(&press(Key::R, Modifiers::NONE), false),
            Some(Action::Random)
        ));
        assert!(shortcut(&press(Key::R, Modifiers::SHIFT), false).is_none());
        assert!(shortcut(&press(Key::N, Modifiers::COMMAND), false).is_none());
    }

    #[test]
    fn escape_only_requests_an_exit_even_while_loading() {
        let events = [
            press(Key::D, Modifiers::NONE),
            press(Key::Escape, Modifiers::NONE),
        ];
        for fullscreen in [false, true] {
            assert!(matches!(
                keyboard_action(&events, fullscreen, true),
                Some(Action::Fullscreen(false))
            ));
        }
        assert!(keyboard_action(&events[..1], false, true).is_none());
    }

    #[test]
    fn fullscreen_can_toggle_while_a_file_loads() {
        let events = [press(Key::F, Modifiers::NONE)];
        for current in [false, true] {
            assert!(matches!(
                keyboard_action(&events, current, true),
                Some(Action::Fullscreen(requested)) if requested != current
            ));
        }
    }

    #[test]
    fn rapid_fullscreen_keys_use_the_last_requested_mode() {
        let toggle = press(Key::F, Modifiers::NONE);
        for second in [toggle.clone(), press(Key::Escape, Modifiers::NONE)] {
            assert!(matches!(
                keyboard_action(&[toggle.clone(), second], false, false),
                Some(Action::Fullscreen(false))
            ));
        }
    }

    #[test]
    fn a_deep_path_leaves_room_for_video_and_controls_at_minimum_size() {
        egui::__run_test_ui(|ui| {
            let bounds = Rect::from_min_size(egui::Pos2::ZERO, vec2(430.0, 360.0));
            let path = PathBuf::from("Camera roll backup/".repeat(48)).join("Cliffside.mp4");
            let (viewport, _) = show_path(ui, bounds, &path, None, true);
            assert!(bounds.contains_rect(viewport));
            assert!(viewport.height() >= bounds.height() / 2.0);
        });
    }

    #[test]
    fn a_deep_library_path_leaves_the_transport_below_the_header() {
        egui::__run_test_ui(|ui| {
            // A wrapped header and a scrollable error can leave only
            // 230 points for the rest of the review at minimum size.
            let bounds = Rect::from_min_size(pos2(0.0, 130.0), vec2(430.0, 230.0));
            let path = PathBuf::from("Camera roll backup/".repeat(48)).join("Cliffside.mp4");
            let (viewport, _) = show_path(ui, bounds, &path, Some((1, 1)), true);
            assert!(viewport.height() - DETAILS_HEIGHT >= 108.0);
        });
    }

    #[test]
    fn held_shortcuts_repeat_slowly_in_the_original_direction() {
        for (key, modifiers, interval, expected) in [
            (
                Key::E,
                Modifiers::NONE,
                0.2,
                Action::Playback(Playback::NextFrame),
            ),
            (
                Key::E,
                Modifiers::SHIFT,
                0.2,
                Action::Playback(Playback::PreviousFrame),
            ),
            (Key::N, Modifiers::NONE, 1.0 / 3.0, Action::Next),
            (Key::N, Modifiers::SHIFT, 1.0 / 3.0, Action::Previous),
            (
                Key::ArrowRight,
                Modifiers::NONE,
                0.2,
                Action::Playback(Playback::Seek(5)),
            ),
            (
                Key::ArrowLeft,
                Modifiers::SHIFT,
                0.2,
                Action::Playback(Playback::Seek(-30)),
            ),
        ] {
            let context = egui::Context::default();
            let mut held = None;
            let mut tick = |time, events, busy| {
                let mut action = None;
                let input = egui::RawInput {
                    time: Some(time),
                    events,
                    ..Default::default()
                };
                context
                    .run_ui(input, |ui| {
                        let pressed = review_shortcut(ui, false, false, busy);
                        action = repeat_shortcut(ui, &mut held, pressed, busy);
                    })
                    .drop_without_applying_deltas();
                action
            };
            let check = |action| match (action, expected) {
                (Some(Action::Next), Action::Next) | (Some(Action::Previous), Action::Previous) => {
                }
                (Some(Action::Playback(actual)), Action::Playback(wanted)) => {
                    assert_eq!(actual, wanted);
                }
                _ => panic!("Unexpected action for {key:?}"),
            };
            check(tick(
                0.0,
                vec![Event::ModifiersChanged(modifiers), press(key, modifiers)],
                false,
            ));
            assert!(tick(0.39, vec![press(key, modifiers)], false).is_none());
            check(tick(0.4, vec![], false));
            assert!(tick(0.399 + interval, vec![], false).is_none());
            check(tick(0.401 + interval, vec![], false));
            assert!(tick(2.0, vec![], true).is_none());
            assert!(tick(2.01, vec![], false).is_none());
            check(tick(2.01 + interval, vec![], false));
            let mut release = press(key, modifiers);
            if let Event::Key { pressed, .. } = &mut release {
                *pressed = false;
            }
            assert!(tick(2.5, vec![release], false).is_none());
            assert!(tick(3.0, vec![], false).is_none());
        }
    }

    #[test]
    fn decisions_and_undo_never_arm_a_repeat() {
        for key in [Key::D, Key::K, Key::S, Key::U] {
            let mut held = None;
            let input = egui::RawInput {
                events: vec![press(key, Modifiers::NONE)],
                ..Default::default()
            };
            egui::Context::default()
                .run_ui(input, |ui| {
                    let pressed = review_shortcut(ui, false, false, false);
                    assert!(repeat_shortcut(ui, &mut held, pressed, false).is_some());
                    assert!(held.is_none());
                })
                .drop_without_applying_deltas();
        }
    }

    #[test]
    fn folder_shortcuts_require_alt_alone_and_an_idle_preview() {
        for (key, expected) in [
            (Key::K, Decision::Keep),
            (Key::S, Decision::Skip),
            (Key::D, Decision::Delete),
        ] {
            let mut event = press(key, Modifiers::ALT);
            assert!(
                matches!(shortcut(&event, false), Some(Action::DecideFolder(decision)) if decision == expected)
            );
            assert!(keyboard_action(std::slice::from_ref(&event), false, true).is_none());
            assert!(shortcut(&press(key, Modifiers::ALT | Modifiers::COMMAND), false).is_none());
            if let Event::Key { repeat, .. } = &mut event {
                *repeat = true;
            }
            assert!(shortcut(&event, false).is_none());
        }
        assert!(shortcut(&press(Key::N, Modifiers::ALT), false).is_none());
        let mut temporary = Session::Files(Review::new(vec!["photo.jpg".into()]));
        assert!(!temporary.apply(Action::DecideFolder(Decision::Delete)));
        assert!(!temporary.can_undo());
    }

    #[test]
    fn folder_click_uses_alt_at_release_even_if_lifted_in_the_same_frame() {
        let ctx = egui::Context::default();
        let mut button = egui::Pos2::ZERO;
        ctx.run_ui(egui::RawInput::default(), |ui| {
            button = ui.button("Delete").rect.center();
        })
        .drop_without_applying_deltas();
        let click = |pressed| Event::PointerButton {
            pos: button,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::ALT,
        };
        let input = egui::RawInput {
            events: vec![Event::PointerMoved(button), click(true), click(false)],
            ..Default::default()
        };
        let mut action = None;
        ctx.run_ui(input, |ui| {
            action = button_action(&ui.button("Delete"), Action::Decide(Decision::Delete));
        })
        .drop_without_applying_deltas();
        assert!(matches!(
            action,
            Some(Action::DecideFolder(Decision::Delete))
        ));
    }

    #[test]
    fn holding_delete_does_not_reject_the_next_file() {
        let mut event = press(Key::D, Modifiers::NONE);
        assert!(matches!(
            shortcut(&event, false),
            Some(Action::Decide(Decision::Delete))
        ));
        if let Event::Key { repeat, .. } = &mut event {
            *repeat = true;
        }
        assert!(shortcut(&event, false).is_none());
    }

    #[test]
    fn frame_steps_respect_direction_and_playback_guards() {
        for (modifiers, expected) in [
            (Modifiers::NONE, Playback::NextFrame),
            (Modifiers::SHIFT, Playback::PreviousFrame),
        ] {
            let events = [press(Key::E, modifiers)];
            assert!(matches!(
                keyboard_action(&events, false, false),
                Some(Action::Playback(command)) if command == expected
            ));
            assert!(keyboard_action(&events, false, true).is_none());
        }
        assert!(shortcut(&press(Key::E, Modifiers::COMMAND), false).is_none());
    }

    #[test]
    fn command_shortcuts_cannot_review_files() {
        for key in [Key::S, Key::K, Key::D] {
            assert!(shortcut(&press(key, Modifiers::COMMAND), false).is_none());
        }
    }

    #[test]
    fn undo_accepts_u_and_platform_shortcuts() {
        for event in [
            press(Key::U, Modifiers::NONE),
            press(Key::Z, Modifiers::CTRL),
            press(Key::Z, Modifiers::MAC_CMD),
        ] {
            assert!(matches!(shortcut(&event, false), Some(Action::Undo)));
        }
    }

    #[test]
    fn shift_extends_relative_seeks() {
        for (key, modifiers, expected) in [
            (Key::ArrowRight, Modifiers::NONE, 5),
            (Key::ArrowLeft, Modifiers::SHIFT, -30),
        ] {
            assert!(
                matches!(shortcut(&press(key, modifiers), false), Some(Action::Playback(Playback::Seek(seconds))) if seconds == expected)
            );
        }
    }

    #[test]
    fn numbers_jump_to_tenths_of_the_video() {
        for (key, expected) in [(Key::Num0, 0.0), (Key::Num5, 50.0), (Key::Num9, 90.0)] {
            assert!(
                matches!(shortcut(&press(key, Modifiers::NONE), false), Some(Action::Playback(Playback::Jump(percent))) if (percent - expected).abs() < f64::EPSILON)
            );
        }
    }

    fn press(key: Key, modifiers: Modifiers) -> Event {
        Event::Key {
            key,
            modifiers,
            physical_key: None,
            pressed: true,
            repeat: false,
        }
    }
}
