//! Run `just run` for the library or pass files for a temporary review.

mod catalog;
mod controls;
mod folders;
mod identity;
mod library;
mod player;
mod review;
mod scan;
#[cfg(test)]
mod test_support;

use std::path::{Path, PathBuf};
use std::time::Duration;

use eframe::egui::{
    self, Align2, Button, Color32, FontId, Key, Rect, RichText, ViewportCommand, pos2, vec2,
};

use library::{Command, Library, Page};
use player::{Playback, Player, State};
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
            creation.egui_ctx.set_theme(egui::Theme::Dark);
            let review = if paths.is_empty() {
                Session::Library(Box::new(Library::start(creation.egui_ctx.clone())))
            } else {
                Session::Files(Review::new(paths))
            };
            let mut player = Player::new(mpv, creation)?;
            player.open(review.current());
            Ok(Box::new(PlayerApp {
                review,
                player,
                last_interaction: 0.0,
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
    last_interaction: f64,
    requested_fullscreen: Option<bool>,
    fullscreen_ready_at: f64,
}

enum Session {
    Files(Review),
    Library(Box<Library>),
}

impl Session {
    fn current(&self) -> Option<&Path> {
        match self {
            Self::Files(review) => review.current(),
            Self::Library(library) => library
                .state
                .current
                .as_ref()
                .map(|item| item.path.as_path()),
        }
    }

    fn can_undo(&self) -> bool {
        match self {
            Self::Files(review) => review.can_undo(),
            Self::Library(library) => library.state.undo.is_some(),
        }
    }

    fn apply(&mut self, action: Action) -> bool {
        match self {
            Self::Library(library) => {
                let target = if matches!(action, Action::Undo) {
                    library.state.undo
                } else {
                    library.state.current.as_ref().map(|item| item.token)
                };
                library.send(Command::Review(action, target));
                false
            }
            Self::Files(review) => match action {
                Action::Decide(decision) => review.decide(decision),
                Action::Next => review.next(),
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

#[derive(Clone, Copy)]
enum Action {
    Decide(Decision),
    Next,
    Previous,
    Undo,
    ReviewSkipped,
    Playback(Playback),
    Fullscreen(bool),
}

impl eframe::App for PlayerApp<'_> {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let Some((bounds, busy)) = self.review_area(ui) else {
            if ui.input(|input| input.key_pressed(Key::Escape)) {
                self.requested_fullscreen = Some(false);
            }
            self.update_fullscreen(ui.ctx());
            return;
        };
        let loading = self.player.state.loading();
        let waiting = loading || busy;
        let fullscreen = self
            .requested_fullscreen
            .unwrap_or_else(|| ui.input(|input| input.viewport().fullscreen.unwrap_or(false)));
        let mut action = ui.input(|input| keyboard_action(&input.events, fullscreen, waiting));
        if matches!(self.review, Session::Library(_))
            && (egui::Popup::is_any_open(ui.ctx())
                || (ui.ctx().egui_wants_keyboard_input()
                    && matches!(action, Some(Action::Playback(_)))))
        {
            action = None;
        }
        if let Some(path) = self.review.current() {
            let mut viewport = show_path(ui, bounds, path);
            if let Session::Library(library) = &self.review
                && let Some(item) = &library.state.current
            {
                viewport.max.y -= DETAILS_HEIGHT;
                ui.painter().text(
                    viewport.left_bottom() + vec2(20.0, 10.0),
                    Align2::LEFT_TOP,
                    &item.details,
                    FontId::proportional(12.0),
                    Color32::from_gray(190),
                );
            }
            ui.painter().rect_filled(viewport, 0, Color32::BLACK);
            self.player.draw(ui, frame, viewport);
            match &self.player.state {
                State::Video => {
                    let controls = controls::show(
                        ui,
                        viewport,
                        &self.player,
                        fullscreen,
                        &mut self.last_interaction,
                    );
                    if !waiting {
                        action = controls.or(action);
                    }
                }
                State::Failed(reason) => {
                    message(
                        ui,
                        viewport,
                        &format!("Cannot preview this file · {reason}"),
                    );
                }
                State::WaitingForStart | State::Loading => message(ui, viewport, "Loading…"),
                _ => {}
            }
        } else {
            self.finished(ui, bounds, &mut action);
        }

        ui.add_enabled_ui(!waiting, |ui| self.actions(ui, bounds, &mut action));
        if loading && !self.player.state.loading() {
            ui.ctx().request_repaint();
        }
        if let Some(action) = action {
            self.apply(ui.ctx(), action);
        }
        self.update_fullscreen(ui.ctx());
    }
}

impl PlayerApp<'_> {
    fn review_area(&mut self, ui: &mut egui::Ui) -> Option<(Rect, bool)> {
        let bounds = ui.max_rect();
        ui.painter()
            .rect_filled(bounds, 0, Color32::from_rgb(25, 25, 29));
        let Session::Library(library) = &mut self.review else {
            return Some((bounds, false));
        };
        if library.poll() {
            let state = &library.state;
            let path = if state.page == Page::Review {
                state.current.as_ref().map(|item| item.path.as_path())
            } else {
                None
            };
            self.player.open(path);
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
                **library = Library::start(ui.ctx().clone());
            }
            return None;
        }
        let (area, command) = folders::show(ui, &library.state, library.busy);
        if let Some(command) = command {
            library.send(command);
        }
        Some((area?, library.busy))
    }

    fn apply(&mut self, context: &egui::Context, action: Action) {
        let changed = match action {
            Action::Playback(command) => {
                if matches!(self.player.state, State::Video)
                    && let Err(error) = self.player.control(command)
                {
                    eprintln!("Could not change playback: {error}");
                }
                false
            }
            Action::Fullscreen(fullscreen) => {
                self.requested_fullscreen = Some(fullscreen);
                false
            }
            _ => self.review.apply(action),
        };
        if changed {
            self.player.open(self.review.current());
        }
        context.request_repaint();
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

    fn actions(&self, ui: &mut egui::Ui, bounds: Rect, action: &mut Option<Action>) {
        let center = pos2(bounds.center().x, bounds.bottom() - 49.0);
        let width = ((bounds.width() - 54.0) / 4.0).min(118.0);
        for (offset, label, command, background) in [
            (-1.5, "Undo    U", Action::Undo, Color32::from_gray(56)),
            (
                -0.5,
                "Delete    D",
                Action::Decide(Decision::Delete),
                Color32::from_rgb(137, 47, 60),
            ),
            (
                0.5,
                "Skip    S",
                Action::Decide(Decision::Skip),
                Color32::from_gray(56),
            ),
            (
                1.5,
                "Keep    K",
                Action::Decide(Decision::Keep),
                Color32::from_rgb(26, 101, 82),
            ),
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
            let button = Button::new(RichText::new(label).color(Color32::WHITE))
                .fill(background)
                .corner_radius(8);
            let mut slot = ui.new_child(egui::UiBuilder::new().max_rect(rect));
            if matches!(command, Action::Undo) && !self.review.can_undo() {
                slot.disable();
            }
            if slot.place(rect, button).clicked() {
                *action = Some(command);
            }
        }
        let (current, remaining) = match &self.review {
            Session::Files(review) => (review.current_decision(), review.remaining()),
            Session::Library(library) => (
                library
                    .state
                    .current
                    .as_ref()
                    .and_then(|item| item.token.decision()),
                library.state.remaining,
            ),
        };
        let decision = match current {
            Some(Decision::Keep) => "Kept",
            Some(Decision::Delete) => "Rejected",
            Some(Decision::Skip) => "Skipped",
            None if matches!(self.review, Session::Library(_)) => "Files stay on disk",
            None => "No files changed",
        };
        let status = match self.review {
            Session::Files(_) => {
                format!("Preview only   ·   {decision}   ·   {remaining} remaining")
            }
            Session::Library(_) => format!("{decision}   ·   {remaining} remaining"),
        };
        ui.painter().text(
            center + vec2(0.0, 32.0),
            Align2::CENTER_CENTER,
            status,
            FontId::proportional(12.0),
            Color32::from_gray(192),
        );
    }

    fn finished(&self, ui: &mut egui::Ui, bounds: Rect, action: &mut Option<Action>) {
        let (text, show_skips) = match &self.review {
            Session::Files(review) => (
                format!(
                    "{} kept   ·   {} rejected   ·   {} skipped",
                    review.kept(),
                    review.rejected(),
                    review.skipped()
                ),
                review.skipped() > 0,
            ),
            Session::Library(library) => (
                library.state.summary(),
                library.state.skipped > 0 && !library.state.scanning && !library.busy,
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
fn show_path(ui: &mut egui::Ui, bounds: Rect, path: &Path) -> Rect {
    let text = ui.painter().layout(
        path.display().to_string(),
        FontId::proportional(15.0),
        Color32::WHITE,
        bounds.width() - 40.0,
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
        let rect = Rect::from_min_size(origin, vec2(bounds.width() - 40.0, height));
        let mut area = ui.new_child(egui::UiBuilder::new().max_rect(rect));
        egui::ScrollArea::vertical()
            .id_salt(path)
            .min_scrolled_height(0.0)
            .stick_to_bottom(true)
            .show(&mut area, |ui| ui.label(text));
    } else {
        ui.painter().galley(origin, text, Color32::WHITE);
    }
    viewport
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
        } else if !loading && action.is_none() {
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
    if modifiers.alt {
        return None;
    }
    if modifiers.command || modifiers.ctrl || modifiers.mac_cmd {
        return (*key == Key::Z && !modifiers.shift).then_some(Action::Undo);
    }
    let step = if modifiers.shift { 30 } else { 5 };
    Some(match key {
        Key::K => Action::Decide(Decision::Keep),
        Key::D => Action::Decide(Decision::Delete),
        Key::S => Action::Decide(Decision::Skip),
        Key::N if modifiers.shift => Action::Previous,
        Key::N => Action::Next,
        Key::U => Action::Undo,
        Key::F => Action::Fullscreen(!fullscreen),
        Key::Escape => Action::Fullscreen(false),
        Key::M => Action::Playback(Playback::Mute),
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
    use egui::{Event, Modifiers};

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
            let viewport = show_path(ui, bounds, &path);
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
            let viewport = show_path(ui, bounds, &path);
            assert!(viewport.height() - DETAILS_HEIGHT >= 108.0);
        });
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
