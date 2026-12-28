//! Draw the transport over the video, independently of review actions.

use std::time::Duration;

use eframe::egui::{
    self, Align2, Button, Color32, FontId, Pos2, Rect, Shape, Slider, Stroke, Ui, Vec2, pos2, vec2,
};

use super::{Action, Playback, Player};
use crate::player::Transport;

#[derive(Default)]
pub struct Panel {
    last_interaction: f64,
    // Fraction of the space left after fitting the panel. Keep its
    // position through fullscreen changes without saving it to disk.
    placement: Option<Vec2>,
}

pub fn show(
    ui: &mut Ui,
    viewport: Rect,
    player: &mut Player<'_>,
    fullscreen: bool,
    panel: &mut Panel,
) -> Option<Action> {
    let bounds = panel.bounds(viewport);
    let settings = player.transport();
    let paused = settings.paused;
    if !panel.visible(ui, viewport, bounds, paused) {
        return None;
    }
    let bounds = panel.interact(ui, viewport, bounds);
    let center = bounds.center();
    let ui = &mut ui.new_child(egui::UiBuilder::new().id_salt("transport").max_rect(bounds));
    let backdrop = player.blurred_backdrop(viewport, bounds, ui.ctx().pixels_per_point());
    panel_surface(ui, bounds, backdrop);
    let y = bounds.top() + 24.0;
    let mut action = volume(ui, bounds.left() + 21.0, y, &settings);
    let middle = pos2(center.x, y);
    let play = icon_button(ui, middle, if paused { "Play" } else { "Pause" });
    if paused {
        triangle(ui, middle + vec2(1.0, 0.0), 12.5);
    } else {
        for x in [-4.5, 4.5] {
            ui.painter().rect_filled(
                Rect::from_center_size(middle + vec2(x, 0.0), vec2(5.5, 19.0)),
                1,
                Color32::WHITE,
            );
        }
    }
    if play.clicked() {
        action = Some(Action::Playback(Playback::Toggle));
    }
    for (offset, direction, seconds, hint) in [
        (-41.0, -1.0, -5, "Back five seconds"),
        (41.0, 1.0, 5, "Forward five seconds"),
    ] {
        let point = middle + vec2(offset, 0.0);
        if icon_button(ui, point, hint).clicked() {
            action = Some(Action::Playback(Playback::Seek(seconds)));
        }
        for x in [-4.5, 4.5] {
            triangle(ui, point + vec2(x, 0.0), direction * 6.0);
        }
    }
    let speed = settings.speed;
    let speed_rect = Rect::from_center_size(pos2(bounds.right() - 69.0, y), vec2(48.0, 30.0));
    if ui
        .place(
            speed_rect,
            Button::new(format!("{speed}×")).frame_when_inactive(false),
        )
        .on_hover_text("Change playback speed")
        .clicked()
    {
        let next = [0.5, 0.75, 1.0, 1.25, 1.5, 2.0]
            .into_iter()
            .find(|rate| *rate > speed)
            .unwrap_or(0.5);
        action = Some(Action::Playback(Playback::Speed(next)));
    }
    let expand = pos2(bounds.right() - 22.0, y);
    if icon_button(ui, expand, "Toggle fullscreen").clicked() {
        action = Some(Action::Fullscreen(!fullscreen));
    }
    for (x, y) in [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)] {
        let corner = expand + vec2(x * 8.0, y * 6.0);
        ui.painter().line(
            vec![
                corner - vec2(x * 5.0, 0.0),
                corner,
                corner - vec2(0.0, y * 5.0),
            ],
            Stroke::new(1.8, Color32::WHITE),
        );
    }
    timeline(
        ui,
        bounds,
        player.position(),
        settings.duration,
        player.previewing(),
    )
    .map(Action::Playback)
    .or(action)
}

impl Panel {
    fn bounds(&self, viewport: Rect) -> Rect {
        let size = vec2((viewport.width() - 24.0).min(520.0), 78.0);
        let space = (viewport.size() - size).max(Vec2::ZERO);
        let offset = self.placement.map_or_else(
            || vec2(space.x * 0.5, (space.y - 30.0).max(0.0)),
            |placement| placement * space,
        );
        Rect::from_min_size(viewport.min + offset, size)
    }

    fn visible(&mut self, ui: &Ui, viewport: Rect, bounds: Rect, paused: bool) -> bool {
        let (now, active) = ui.input(|input| {
            let active = input.pointer.is_decidedly_dragging()
                || input
                    .pointer
                    .hover_pos()
                    .is_some_and(|p| bounds.contains(p))
                || input
                    .events
                    .iter()
                    .any(|e| matches!(e, egui::Event::PointerMoved(_) | egui::Event::Key { .. }));
            (input.time, active)
        });
        if active || paused || ui.memory(|m| m.focused().is_some()) {
            self.last_interaction = now;
        }
        // Hide the panel after two seconds of uninterrupted playback.
        let visible = now - self.last_interaction <= 2.0;
        if !visible && ui.rect_contains_pointer(viewport) && !egui::Popup::is_any_open(ui.ctx()) {
            ui.ctx().set_cursor_icon(egui::CursorIcon::None);
        }
        visible
    }

    fn interact(&mut self, ui: &mut Ui, viewport: Rect, bounds: Rect) -> Rect {
        use egui::{CursorIcon, Key, Modifiers, Sense};

        // Register the background first so sliders and buttons get
        // their own gestures wherever they overlap the panel.
        let response = ui.interact(
            bounds,
            ui.make_persistent_id("move transport"),
            Sense::click_and_drag(),
        );
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::Button, true, "Move playback controls")
        });
        let mut delta = response.drag_delta();
        if response.has_focus() {
            ui.memory_mut(|memory| {
                memory.set_focus_lock_filter(
                    response.id,
                    egui::EventFilter {
                        horizontal_arrows: true,
                        vertical_arrows: true,
                        ..Default::default()
                    },
                );
            });
            delta += ui.input_mut(|input| {
                let mut arrow = |key| f32::from(input.consume_key(Modifiers::NONE, key));
                vec2(
                    arrow(Key::ArrowRight) - arrow(Key::ArrowLeft),
                    arrow(Key::ArrowDown) - arrow(Key::ArrowUp),
                ) * 12.0
            });
        }
        let reset = response.double_clicked()
            || (response.clicked() && response.interact_pointer_pos().is_none());
        if reset {
            self.placement = None;
        } else if delta != Vec2::ZERO {
            let room = (viewport.size() - bounds.size()).max(Vec2::splat(1.0));
            self.placement = Some(
                ((bounds.min - viewport.min + delta) / room).clamp(Vec2::ZERO, Vec2::splat(1.0)),
            );
        }
        let moved = self.bounds(viewport);
        if response.has_focus() {
            ui.painter().rect_stroke(
                moved,
                12,
                (2.0, Color32::from_rgb(99, 175, 255)),
                egui::StrokeKind::Outside,
            );
        }
        let cursor = if response.dragged() {
            CursorIcon::Grabbing
        } else {
            CursorIcon::Grab
        };
        response.on_hover_and_drag_cursor(cursor).on_hover_text(
            "Drag or use the arrow keys to move. Double-click or press Enter to reset.",
        );
        moved
    }
}

fn panel_surface(ui: &mut Ui, bounds: Rect, backdrop: Option<egui::TextureId>) {
    // Let the image tint the transport while keeping its icons legible.
    ui.painter().add(
        egui::epaint::RectShape::filled(
            bounds.translate(vec2(0.0, 3.0)),
            13,
            Color32::from_black_alpha(54),
        )
        .with_blur_width(10.0),
    );
    if let Some(texture) = backdrop {
        ui.painter().add(
            egui::epaint::RectShape::filled(bounds, 13, Color32::WHITE)
                .with_texture(texture, Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0))),
        );
    }
    ui.painter().rect(
        bounds,
        13,
        Color32::from_rgba_unmultiplied(44, 44, 51, 166),
        Stroke::new(1.0, Color32::from_white_alpha(30)),
        egui::StrokeKind::Inside,
    );
    ui.spacing_mut().slider_rail_height = 3.0;
    let visuals = ui.visuals_mut();
    visuals.selection.bg_fill = Color32::from_rgb(30, 124, 255);
    visuals.widgets.inactive.bg_fill = Color32::from_white_alpha(60);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.7, Color32::WHITE);
}

fn volume(ui: &mut Ui, x: f32, y: f32, settings: &Transport) -> Option<Action> {
    let point = pos2(x, y);
    let muted = settings.muted;
    let pressed = icon_button(ui, point, if muted { "Unmute" } else { "Mute" }).clicked();
    let painter = ui.painter();
    painter.rect_filled(
        Rect::from_center_size(point - vec2(6.0, 0.0), vec2(5.0, 7.0)),
        1,
        Color32::WHITE,
    );
    painter.add(Shape::convex_polygon(
        vec![
            point - vec2(7.0, 0.0),
            point - vec2(0.5, 7.0),
            point + vec2(-0.5, 7.0),
        ],
        Color32::WHITE,
        Stroke::NONE,
    ));
    let stroke = Stroke::new(1.5, Color32::WHITE);
    if muted {
        for sign in [-1.0, 1.0] {
            painter.line_segment(
                [
                    point + vec2(3.0, -sign * 3.0),
                    point + vec2(9.0, sign * 3.0),
                ],
                stroke,
            );
        }
    } else {
        for radius in [5.0, 9.0] {
            let arc = (-4_i16..=4)
                .map(|i| {
                    let angle = f32::from(i) * 0.19;
                    point + radius * vec2(angle.cos(), angle.sin())
                })
                .collect();
            painter.line(arc, stroke);
        }
    }
    let mut level = settings.volume;
    let slider = Slider::new(&mut level, 0.0..=100.0)
        .handle_shape(egui::style::HandleShape::Circle)
        .show_value(false)
        .trailing_fill(true);
    let rect = Rect::from_center_size(pos2(x + 56.0, y), vec2(78.0, 22.0));
    let mut volume = ui.new_child(egui::UiBuilder::new().id_salt("volume").max_rect(rect));
    volume.spacing_mut().interact_size.y = 19.0;
    let handle = &mut volume.visuals_mut().widgets.inactive;
    handle.bg_fill = Color32::from_rgb(178, 181, 190);
    handle.fg_stroke = Stroke::new(0.75, Color32::from_black_alpha(65));
    if place_slider(&mut volume, rect, slider, "Volume").changed() {
        return Some(Action::Playback(Playback::Volume(level)));
    }
    pressed.then_some(Action::Playback(Playback::Mute))
}

fn timeline(
    ui: &mut Ui,
    bounds: Rect,
    position: Option<f64>,
    duration: Option<f64>,
    previewing: bool,
) -> Option<Playback> {
    let duration = duration.filter(|d| d.is_finite() && *d > 0.0)?;
    let position = position?.clamp(0.0, duration);
    let y = bounds.bottom() - 19.0;
    let font = FontId::proportional(13.0);
    let color = Color32::from_gray(234);
    let elapsed = ui
        .painter()
        .layout_no_wrap(clock(position), font.clone(), color);
    let end = ui
        .painter()
        .layout_no_wrap(clock(duration), font.clone(), color);
    let edge = elapsed.size().x.max(end.size().x);
    let mut percent = 100.0 * (position / duration);
    let slider = Slider::new(&mut percent, 0.0..=100.0)
        .show_value(false)
        .smart_aim(false)
        .handle_shape(egui::style::HandleShape::Rect { aspect_ratio: 0.18 });
    let rect = Rect::from_center_size(
        pos2(bounds.center().x, y),
        vec2(bounds.shrink(24.0 + edge).width(), 22.0),
    );
    // The rail uses the inactive fill. Only the playhead switches
    // to the hovered and active fills.
    let mut track = ui.new_child(egui::UiBuilder::new().id_salt("timeline").max_rect(rect));
    let widgets = &mut track.visuals_mut().widgets;
    for handle in [&mut widgets.hovered, &mut widgets.active] {
        handle.bg_fill = Color32::WHITE;
        handle.fg_stroke.color = Color32::WHITE;
    }
    let response = place_slider(&mut track, rect, slider, "Playback position");
    // The slider senses drags. Also register clicks so egui supplies
    // the pointer position for a press and release in the same frame.
    let _ = response.interact(egui::Sense::click());

    let elapsed = if response.changed() {
        ui.painter()
            .layout_no_wrap(clock(duration * (percent / 100.0)), font, color)
    } else {
        elapsed
    };
    let elapsed_rect =
        Align2::LEFT_CENTER.anchor_size(pos2(bounds.left() + 13.0, y), elapsed.size());
    ui.painter().galley(elapsed_rect.min, elapsed, color);
    let end_rect = Align2::RIGHT_CENTER.anchor_size(pos2(bounds.right() - 13.0, y), end.size());
    ui.painter().galley(end_rect.min, end, color);

    let down = response.is_pointer_button_down_on();
    let (pressed, released, moved) = ui.input(|input| {
        let pointer = &input.pointer;
        (
            pointer.any_pressed(),
            pointer.any_released(),
            pointer.delta().x != 0.0,
        )
    });
    let on_timeline = response.interact_pointer_pos().is_some();
    if pressed && down {
        // Claim the drag now. Waiting for egui's movement threshold
        // loses the release point if both arrive in the next frame.
        ui.ctx().set_dragged_id(response.id);
    }
    if (previewing && !down) || (pressed && on_timeline) {
        return Some(Playback::Jump(percent));
    }
    if !response.changed() {
        return None;
    }
    if down {
        return moved.then_some(Playback::Preview(percent));
    }
    // A stationary click already sought on press, even if the clock
    // advanced. A quick drag can first move on the release frame.
    (moved || !released || !on_timeline).then_some(Playback::Jump(percent))
}

fn place_slider(ui: &mut Ui, rect: Rect, slider: Slider<'_>, label: &str) -> egui::Response {
    // Egui takes the rail length from the style, even inside a
    // wider placement rectangle.
    ui.spacing_mut().slider_width = rect.width();
    let response = ui.place(rect, slider);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Slider, true, label));
    response
}

fn icon_button(ui: &mut Ui, center: Pos2, hint: &str) -> egui::Response {
    let rect = Rect::from_center_size(center, vec2(32.0, 32.0));
    let response = ui.place(
        rect,
        Button::new("").frame_when_inactive(false).corner_radius(6),
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, hint));
    response.on_hover_text(hint)
}

fn triangle(ui: &Ui, center: Pos2, radius: f32) {
    ui.painter().add(Shape::convex_polygon(
        vec![
            center - vec2(0.8 * radius, radius),
            center + vec2(radius, 0.0),
            center + vec2(-0.8 * radius, radius),
        ],
        Color32::WHITE,
        Stroke::NONE,
    ));
}

/// Format elapsed seconds, e.g. 75.5 becomes 01:15.
fn clock(seconds: f64) -> String {
    let total = Duration::try_from_secs_f64(seconds)
        .unwrap_or_default()
        .as_secs();
    let minutes = total / 60;
    let seconds = total % 60;
    if minutes >= 60 {
        format!("{}:{:02}:{seconds:02}", minutes / 60, minutes % 60)
    } else {
        format!("{minutes:02}:{seconds:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, Key, Modifiers, PointerButton, RawInput};

    #[test]
    fn only_idle_playback_over_the_video_hides_the_cursor() {
        let context = egui::Context::default();
        let mut panel = Panel::default();
        let viewport = Rect::from_min_size(pos2(0.0, 0.0), vec2(640.0, 480.0));
        let bounds = panel.bounds(viewport);
        let mut hidden = |time, pointer: Option<Pos2>, paused| {
            let input = RawInput {
                time: Some(time),
                events: pointer.into_iter().map(Event::PointerMoved).collect(),
                ..RawInput::default()
            };
            let output = context.run_ui(input, |ui| {
                panel.visible(ui, viewport, bounds, paused);
            });
            let hidden = output.platform_output.cursor_icon == egui::CursorIcon::None;
            output.drop_without_applying_deltas();
            hidden
        };
        assert!(!hidden(1.0, Some(viewport.center()), false));
        assert!(!hidden(2.9, None, false));
        assert!(hidden(3.1, None, false));
        assert!(!hidden(3.2, Some(pos2(150.0, 125.0)), false));
        assert!(hidden(5.3, None, false));
        egui::Popup::open_id(&context, egui::Id::unique("file"));
        assert!(!hidden(5.4, None, false));
        egui::Popup::close_all(&context);
        assert!(hidden(5.5, None, false));
        assert!(!hidden(5.6, None, true));
        assert!(!hidden(6.0, Some(pos2(300.0, 510.0)), false));
        assert!(!hidden(9.0, None, false));
    }

    #[test]
    fn the_blurred_video_stays_inside_the_moved_panel() {
        let context = egui::Context::default();
        let panel = Rect::from_min_size(pos2(38.0, 115.0), vec2(520.0, 78.0));
        let video = egui::TextureId::User(1);
        let output = context.run_ui(RawInput::default(), |ui| {
            panel_surface(ui, panel, Some(video));
        });
        let backdrop = output
            .shapes
            .iter()
            .find(|paint| paint.shape.texture_id() == video)
            .unwrap();
        assert_eq!(backdrop.shape.visual_bounding_rect(), panel);
        output.drop_without_applying_deltas();
    }

    #[test]
    fn dragging_the_panel_clamps_it_and_preserves_placement_on_resize() {
        let context = egui::Context::default();
        let mut panel = Panel::default();
        let viewport = Rect::from_min_size(pos2(0.0, 0.0), vec2(900.0, 540.0));
        let initial = panel.bounds(viewport);
        assert_eq!(initial.center(), pos2(450.0, 471.0));
        let start = initial.center_top() + vec2(0.0, 5.0);
        let mut frame = |events| {
            let input = RawInput {
                screen_rect: Some(viewport),
                events,
                ..RawInput::default()
            };
            context
                .run_ui(input, |ui| {
                    let bounds = panel.bounds(viewport);
                    panel.interact(ui, viewport, bounds);
                })
                .drop_without_applying_deltas();
            panel.bounds(viewport)
        };
        frame(vec![]);
        frame(vec![Event::PointerMoved(start), button(start, true)]);
        let moved = frame(vec![Event::PointerMoved(pos2(-30.0, -20.0))]);
        assert_eq!(moved.min, viewport.min);
        assert!(viewport.contains_rect(moved));
        let small = Rect::from_min_size(pos2(0.0, 125.0), vec2(430.0, 108.0));
        assert_eq!(panel.bounds(small).min, small.min);
        assert!(small.contains_rect(panel.bounds(small)));
    }

    #[test]
    fn volume_still_responds_using_the_last_settings_during_a_seek() {
        let context = egui::Context::default();
        let settings = Transport {
            muted: true,
            paused: true,
            speed: 1.0,
            volume: 95.0,
            duration: Some(12.0),
        };
        let middle = pos2(96.0, 40.0);
        let mut action = None;
        for events in [
            vec![],
            vec![Event::PointerMoved(middle), button(middle, true)],
        ] {
            context
                .run_ui(
                    RawInput {
                        events,
                        ..RawInput::default()
                    },
                    |ui| {
                        action = volume(ui, 40.0, 40.0, &settings);
                    },
                )
                .drop_without_applying_deltas();
        }
        assert!(
            matches!(action, Some(Action::Playback(Playback::Volume(v))) if (v - 50.0).abs() < 1.0)
        );
    }

    #[test]
    fn dragging_the_timeline_leaves_the_panel_in_place() {
        let context = egui::Context::default();
        let mut panel = Panel::default();
        let viewport = Rect::from_min_size(Pos2::ZERO, vec2(900.0, 540.0));
        let initial = panel.bounds(viewport);
        let point = initial.center_bottom() - vec2(60.0, 19.0);
        let mut action = None;
        for events in [
            vec![],
            vec![Event::PointerMoved(point), button(point, true)],
            vec![Event::PointerMoved(point + vec2(100.0, 5.0))],
        ] {
            let input = RawInput {
                screen_rect: Some(viewport),
                events,
                ..RawInput::default()
            };
            context
                .run_ui(input, |ui| {
                    let bounds = panel.interact(ui, viewport, initial);
                    assert_eq!(bounds, initial);
                    action = timeline(ui, bounds, Some(0.0), Some(100.0), false);
                })
                .drop_without_applying_deltas();
        }
        assert!(matches!(action, Some(Playback::Preview(_))));
    }

    #[test]
    fn keyboard_moves_and_resets_the_focused_panel() {
        let context = egui::Context::default();
        let mut panel = Panel::default();
        let viewport = Rect::from_min_size(Pos2::ZERO, vec2(900.0, 540.0));
        let initial = panel.bounds(viewport);
        let mut frame = |events| {
            context
                .run_ui(
                    RawInput {
                        screen_rect: Some(viewport),
                        events,
                        ..RawInput::default()
                    },
                    |ui| {
                        let bounds = panel.bounds(viewport);
                        panel.interact(ui, viewport, bounds);
                    },
                )
                .drop_without_applying_deltas();
            panel.bounds(viewport)
        };
        frame(vec![]);
        frame(vec![key(Key::Tab)]);
        assert!(frame(vec![key(Key::ArrowUp)]).top() < initial.top());
        assert_eq!(frame(vec![key(Key::Enter)]), initial);
    }

    #[test]
    fn playhead_stays_solid_white_on_hover_and_drag() {
        let context = egui::Context::default();
        crate::desktop::configure(&context);
        let bounds = Rect::from_min_size(pos2(20.0, 20.0), vec2(520.0, 78.0));
        let center = bounds.center_bottom() - vec2(0.0, 19.0);
        let paint = |events| {
            let frame = context.run_ui(
                RawInput {
                    events,
                    ..RawInput::default()
                },
                |ui| {
                    panel_surface(ui, bounds, None);
                    timeline(ui, bounds, Some(50.0), Some(100.0), false);
                },
            );
            let colors = frame
                .shapes
                .iter()
                .find_map(|paint| match &paint.shape {
                    Shape::Rect(handle) if handle.rect.width() < handle.rect.height() => {
                        Some((handle.fill, handle.stroke.color))
                    }
                    _ => None,
                })
                .unwrap();
            frame.drop_without_applying_deltas();
            colors
        };
        paint(vec![]);
        for event in [
            Event::PointerMoved(center),
            button(center, true),
            Event::PointerMoved(center + vec2(40.0, 0.0)),
        ] {
            assert_eq!(paint(vec![event]), (Color32::WHITE, Color32::WHITE));
        }
    }

    #[test]
    fn clicking_seeks_on_press_and_paints_the_target_clock_in_the_same_frame() {
        let context = egui::Context::default();
        let point = pos2(280.0, 79.0);
        assert!(timeline_frame(&context, 0.0, false, vec![]).0.is_none());

        let (action, elapsed) = timeline_frame(
            &context,
            0.0,
            false,
            vec![Event::PointerMoved(point), button(point, true)],
        );
        let Some(Playback::Jump(percent)) = action else {
            panic!("A press on the rail must seek immediately");
        };
        assert!((49.0..51.0).contains(&percent));
        assert_eq!(elapsed, clock(100.0 * (percent / 100.0)));
        assert!(
            timeline_frame(&context, percent + 1.0, false, vec![button(point, false)])
                .0
                .is_none()
        );
    }

    #[test]
    fn a_click_completed_in_one_frame_seeks_once() {
        let context = egui::Context::default();
        let point = pos2(280.0, 79.0);
        assert!(timeline_frame(&context, 0.0, false, vec![]).0.is_none());
        let (action, elapsed) = timeline_frame(
            &context,
            0.0,
            false,
            vec![
                Event::PointerMoved(point),
                button(point, true),
                button(point, false),
            ],
        );
        let Some(Playback::Jump(percent)) = action else {
            panic!("A press and release in the same frame must seek");
        };
        assert!((49.0..51.0).contains(&percent));
        assert_eq!(elapsed, clock(100.0 * (percent / 100.0)));
        assert!(timeline_frame(&context, percent, false, vec![]).0.is_none());
    }

    #[test]
    fn movement_first_reported_on_release_seeks_to_the_release_point() {
        let context = egui::Context::default();
        let press = pos2(170.0, 79.0);
        let release = pos2(280.0, 79.0);
        timeline_frame(&context, 0.0, false, vec![]);
        let (action, _) = timeline_frame(
            &context,
            0.0,
            false,
            vec![Event::PointerMoved(press), button(press, true)],
        );
        let Some(Playback::Jump(start)) = action else {
            panic!("Pressing the rail must seek immediately");
        };
        let (action, _) = timeline_frame(
            &context,
            start,
            false,
            vec![Event::PointerMoved(release), button(release, false)],
        );
        assert!(matches!(action, Some(Playback::Jump(end)) if (49.0..51.0).contains(&end)));
    }

    #[test]
    fn dragging_previews_motion_and_seeks_exactly_on_stationary_or_outside_release() {
        for release_y in [79.0, 125.0] {
            let context = egui::Context::default();
            let press = pos2(180.0, 79.0);
            let drag = pos2(430.0, 79.0);
            assert!(timeline_frame(&context, 0.0, false, vec![]).0.is_none());
            let (action, _) = timeline_frame(
                &context,
                0.0,
                false,
                vec![Event::PointerMoved(press), button(press, true)],
            );
            let Some(Playback::Jump(pressed)) = action else {
                panic!("A press must update the position before dragging");
            };
            let (action, elapsed) =
                timeline_frame(&context, pressed, false, vec![Event::PointerMoved(drag)]);
            let Some(Playback::Preview(preview)) = action else {
                panic!("Dragging must request a preview");
            };
            assert!(preview > pressed);
            assert_eq!(elapsed, clock(100.0 * (preview / 100.0)));
            assert!(timeline_frame(&context, preview, true, vec![]).0.is_none());

            let release = pos2(drag.x, release_y);
            let (action, _) = timeline_frame(
                &context,
                preview,
                true,
                vec![Event::PointerMoved(release), button(release, false)],
            );
            assert!(
                matches!(action, Some(Playback::Jump(percent)) if (percent - preview).abs() < 0.01)
            );
        }
    }

    #[test]
    fn keyboard_changes_seek_exactly() {
        let context = egui::Context::default();
        assert!(timeline_frame(&context, 40.0, false, vec![]).0.is_none());
        assert!(
            timeline_frame(&context, 40.0, false, vec![key(Key::Tab)])
                .0
                .is_none()
        );
        let (action, elapsed) = timeline_frame(&context, 40.0, false, vec![key(Key::ArrowRight)]);
        let Some(Playback::Jump(percent)) = action else {
            panic!("Keyboard changes to the timeline must seek exactly");
        };
        assert!(percent > 40.0);
        assert_eq!(elapsed, clock(100.0 * (percent / 100.0)));
    }

    #[test]
    fn scrubber_reaches_both_timestamps() {
        egui::__run_test_ui(|ui| {
            let rect = Rect::from_min_size(pos2(50.0, 40.0), vec2(400.0, 22.0));
            let mut percent = 0.0;
            let slider = Slider::new(&mut percent, 0.0..=100.0).show_value(false);
            let response = place_slider(ui, rect, slider, "Playback position");
            assert!(response.rect.x_range().contains(rect.left() + 1.0));
            assert!(response.rect.x_range().contains(rect.right() - 1.0));
        });
    }

    #[test]
    fn timestamps_include_hours_only_for_long_videos() {
        assert_eq!(clock(0.0), "00:00");
        assert_eq!(clock(3599.96), "59:59");
        assert_eq!(clock(3601.0), "1:00:01");
    }

    fn timeline_frame(
        context: &egui::Context,
        position: f64,
        previewing: bool,
        events: Vec<Event>,
    ) -> (Option<Playback>, String) {
        let bounds = Rect::from_min_size(pos2(20.0, 20.0), vec2(520.0, 78.0));
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(560.0, 160.0))),
            events,
            ..RawInput::default()
        };
        let mut action = None;
        let frame = context.run_ui(input, |ui| {
            action = timeline(ui, bounds, Some(position), Some(100.0), previewing);
        });
        let elapsed = frame.shapes.iter().find_map(|shape| match &shape.shape {
            Shape::Text(text) if text.pos.x < bounds.center().x => Some(text.galley.text()),
            _ => None,
        });
        let elapsed = elapsed.unwrap().to_owned();
        frame.drop_without_applying_deltas();
        (action, elapsed)
    }

    fn button(pos: Pos2, pressed: bool) -> Event {
        Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        }
    }

    fn key(key: Key) -> Event {
        Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }
    }
}
