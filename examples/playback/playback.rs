//! From this directory, run `cargo run --example playback -- a.mp4`.
//! All decisions disappear when the window closes.

mod controls;
mod player;
mod review;

use std::path::{Path, PathBuf};

use eframe::egui::{
    self, Align2, Button, Color32, FontId, Key, Rect, RichText, ViewportCommand, pos2, vec2,
};

use player::{Playback, Player, State};
use review::{Decision, Review};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let paths = std::env::args_os()
        .skip(1)
        .map(std::path::absolute)
        .collect::<Result<Vec<PathBuf>, _>>()?;
    if paths.is_empty() {
        return Err("Supply one or more local images or videos as arguments.".into());
    }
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
            let review = Review::new(paths);
            let mut player = Player::new(mpv, creation)?;
            player.open(review.current());
            Ok(Box::new(PlayerApp {
                review,
                player,
                last_interaction: 0.0,
            }))
        }),
    )?;
    Ok(())
}

struct PlayerApp<'a> {
    review: Review,
    player: Player<'a>,
    last_interaction: f64,
}

#[derive(Clone, Copy)]
enum Action {
    Decide(Decision),
    Undo,
    ReviewSkipped,
    Playback(Playback),
    Fullscreen,
}

impl eframe::App for PlayerApp<'_> {
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let bounds = ui.max_rect();
        ui.painter()
            .rect_filled(bounds, 0, Color32::from_rgb(25, 25, 29));
        let waiting = self.player.state.loading();
        let mut action = ui.input(|input| input.events.iter().find_map(shortcut));
        if let Some(path) = self.review.current() {
            let viewport = show_path(ui, bounds, path);
            ui.painter().rect_filled(viewport, 0, Color32::BLACK);
            self.player.draw(ui, frame, viewport);
            match &self.player.state {
                State::Video => {
                    let controls =
                        controls::show(ui, viewport, &self.player, &mut self.last_interaction);
                    action = controls.or(action);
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

        // A key pressed during loading still belongs to the old frame.
        // Wait until the new frame has actually been presented.
        ui.add_enabled_ui(!waiting, |ui| self.actions(ui, bounds, &mut action));
        if waiting {
            if !self.player.state.loading() {
                ui.ctx().request_repaint();
            }
        } else if let Some(action) = action {
            self.apply(ui.ctx(), action);
        }
    }
}

impl PlayerApp<'_> {
    fn apply(&mut self, context: &egui::Context, action: Action) {
        let changed = match action {
            Action::Decide(decision) => self.review.decide(decision),
            Action::Undo => self.review.undo(),
            Action::ReviewSkipped => {
                self.review.review_skipped();
                true
            }
            Action::Playback(command) => {
                if matches!(self.player.state, State::Video)
                    && let Err(error) = self.player.control(command)
                {
                    eprintln!("Could not change playback: {error}");
                }
                false
            }
            Action::Fullscreen => {
                let fullscreen = context.input(|i| i.viewport().fullscreen.unwrap_or(false));
                context.send_viewport_cmd(ViewportCommand::Fullscreen(!fullscreen));
                false
            }
        };
        if changed {
            self.player.open(self.review.current());
        }
        context.request_repaint();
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
        let status = format!(
            "Preview only   ·   No files changed   ·   {} remaining",
            self.review.remaining()
        );
        ui.painter().text(
            center + vec2(0.0, 32.0),
            Align2::CENTER_CENTER,
            status,
            FontId::proportional(12.0),
            Color32::from_gray(192),
        );
    }

    fn finished(&self, ui: &mut egui::Ui, bounds: Rect, action: &mut Option<Action>) {
        message(
            ui,
            bounds,
            &format!(
                "{} kept   ·   {} rejected   ·   {} skipped",
                self.review.kept(),
                self.review.rejected(),
                self.review.skipped()
            ),
        );
        if self.review.skipped() > 0 {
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
    let height = text.size().y.min(bounds.height() * 0.25);
    let mut viewport = bounds;
    viewport.max.y -= 86.0 + height;
    let origin = viewport.left_bottom() + vec2(20.0, 13.0);
    if height < text.size().y {
        let rect = Rect::from_min_size(origin, vec2(bounds.width() - 40.0, height));
        let mut area = ui.new_child(egui::UiBuilder::new().max_rect(rect));
        egui::ScrollArea::vertical()
            .id_salt(path)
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

fn shortcut(event: &egui::Event) -> Option<Action> {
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
        Key::U => Action::Undo,
        Key::F => Action::Fullscreen,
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
    fn holding_delete_does_not_reject_the_next_file() {
        let mut event = press(Key::D, Modifiers::NONE);
        assert!(matches!(
            shortcut(&event),
            Some(Action::Decide(Decision::Delete))
        ));
        if let Event::Key { repeat, .. } = &mut event {
            *repeat = true;
        }
        assert!(shortcut(&event).is_none());
    }

    #[test]
    fn command_shortcuts_cannot_review_files() {
        for key in [Key::S, Key::K, Key::D] {
            assert!(shortcut(&press(key, Modifiers::COMMAND)).is_none());
        }
    }

    #[test]
    fn undo_accepts_u_and_platform_shortcuts() {
        for event in [
            press(Key::U, Modifiers::NONE),
            press(Key::Z, Modifiers::CTRL),
            press(Key::Z, Modifiers::MAC_CMD),
        ] {
            assert!(matches!(shortcut(&event), Some(Action::Undo)));
        }
    }

    #[test]
    fn shift_extends_relative_seeks() {
        for (key, modifiers, expected) in [
            (Key::ArrowRight, Modifiers::NONE, 5),
            (Key::ArrowLeft, Modifiers::SHIFT, -30),
        ] {
            assert!(
                matches!(shortcut(&press(key, modifiers)), Some(Action::Playback(Playback::Seek(seconds))) if seconds == expected)
            );
        }
    }

    #[test]
    fn numbers_jump_to_tenths_of_the_video() {
        for (key, expected) in [(Key::Num0, 0.0), (Key::Num5, 50.0), (Key::Num9, 90.0)] {
            assert!(
                matches!(shortcut(&press(key, Modifiers::NONE)), Some(Action::Playback(Playback::Jump(percent))) if (percent - expected).abs() < f64::EPSILON)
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
