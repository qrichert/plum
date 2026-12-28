//! Inspect decoded stills without changing the review layout.

use eframe::egui::{self, Button, Color32, CursorIcon, Key, Rect, Sense, Ui, Vec2, vec2};
use libmpv2::Mpv;

// mpv uses log2 magnification. Stop at 32 times the fitted size.
const MAX_ZOOM: f32 = 5.0;

pub(super) struct View {
    size: Vec2,
    zoom: f32,
    pan: Vec2,
}

impl View {
    pub(super) fn from_image(mpv: &Mpv) -> libmpv2::Result<Self> {
        // Image sizes fit within the exact integer range of `f32`.
        #[expect(clippy::cast_precision_loss)]
        let dimension = |name| {
            mpv.get_property::<i64>(name)
                .map(|value| value.max(1) as f32)
        };
        let mut size = vec2(
            dimension("video-out-params/dw")?,
            dimension("video-out-params/dh")?,
        );
        if mpv
            .get_property::<i64>("video-out-params/rotate")
            .unwrap_or(0)
            % 180
            != 0
        {
            std::mem::swap(&mut size.x, &mut size.y);
        }
        Ok(Self::new(size))
    }

    fn new(size: Vec2) -> Self {
        Self {
            size,
            zoom: 0.0,
            pan: Vec2::ZERO,
        }
    }

    pub(super) fn show(&mut self, ui: &mut Ui, viewport: Rect, enabled: bool) -> bool {
        if !viewport.is_positive() {
            return false;
        }
        let mut overlay = ui.new_child(egui::UiBuilder::new().id_salt("image").max_rect(viewport));
        if !enabled {
            overlay.disable();
        }
        let image = overlay.interact(viewport, overlay.make_persistent_id("pan"), Sense::drag());
        let mut delta = 0.0;
        let mut anchor = Vec2::ZERO;
        let mut drag = Vec2::ZERO;
        if enabled {
            if let Some(pointer) = image.hover_pos() {
                anchor = pointer - viewport.center();
                // Scrolling 200 points doubles the magnification.
                delta = ui.input(|input| {
                    input.zoom_delta().log2() + input.smooth_scroll_delta().y / 200.0
                });
            }
            if self.zoom > 0.0 {
                drag = image.drag_delta();
                let cursor = if image.dragged() {
                    CursorIcon::Grabbing
                } else {
                    CursorIcon::Grab
                };
                image.on_hover_and_drag_cursor(cursor);
            }
            if !ui.ctx().egui_wants_keyboard_input() {
                ui.input(|input| {
                    let mods = input.modifiers;
                    if mods.command || mods.ctrl || mods.alt || mods.mac_cmd {
                        return;
                    }
                    if input.key_pressed(Key::Plus) || input.key_pressed(Key::Equals) {
                        delta = 0.5;
                        anchor = Vec2::ZERO;
                    } else if input.key_pressed(Key::Minus) {
                        delta = -0.5;
                        anchor = Vec2::ZERO;
                    } else if input.key_pressed(Key::Num0) {
                        delta = -self.zoom;
                    }
                    // Move a tenth of the viewport per arrow press.
                    let axis =
                        |a, b| f32::from(input.key_pressed(a)) - f32::from(input.key_pressed(b));
                    drag += viewport.size()
                        * 0.1
                        * vec2(
                            axis(Key::ArrowLeft, Key::ArrowRight),
                            axis(Key::ArrowUp, Key::ArrowDown),
                        );
                });
            }
        }
        if let Some(step) = self.buttons(&mut overlay, viewport) {
            delta = step;
            anchor = Vec2::ZERO;
        }
        self.adjust(viewport.size(), delta, anchor, drag)
    }

    fn buttons(&self, ui: &mut Ui, viewport: Rect) -> Option<f32> {
        let bounds =
            Rect::from_min_size(viewport.right_top() + vec2(-132.0, 8.0), vec2(124.0, 34.0));
        ui.painter()
            .rect_filled(bounds, 9, Color32::from_black_alpha(185));
        let mut action = None;
        for (x, label, step, hint) in [
            (-38.0, "−", -0.5, "Zoom out (−)"),
            (0.0, "Fit", -self.zoom, "Fit image (0)"),
            (38.0, "+", 0.5, "Zoom in (+)"),
        ] {
            let rect = Rect::from_center_size(bounds.center() + vec2(x, 0.0), vec2(36.0, 26.0));
            if ui
                .place(rect, Button::new(label).frame_when_inactive(false))
                .on_hover_text(hint)
                .clicked()
            {
                action = Some(step);
            }
        }
        action
    }

    fn adjust(&mut self, viewport: Vec2, delta: f32, anchor: Vec2, drag: Vec2) -> bool {
        let zoom = (self.zoom + delta).clamp(0.0, MAX_ZOOM);
        let fit = self.size * (viewport / self.size).min_elem();
        let size = fit * zoom.exp2();
        // mpv expresses the offset as a fraction of the scaled image.
        // Keep the pixel under the pointer fixed as that size changes.
        let pan = self.pan + drag / size + (anchor / size - anchor / (fit * self.zoom.exp2()));
        let limit = ((size - viewport) * 0.5 / size).max(Vec2::ZERO);
        let pan = pan.clamp(-limit, limit);
        let changed = self.zoom.to_bits() != zoom.to_bits() || self.pan != pan;
        self.zoom = zoom;
        self.pan = pan;
        changed
    }

    pub(super) fn apply(&self, mpv: &Mpv) -> libmpv2::Result<()> {
        mpv.set_property("video-zoom", f64::from(self.zoom))?;
        mpv.set_property("video-pan-x", f64::from(self.pan.x))?;
        mpv.set_property("video-pan-y", f64::from(self.pan.y))
    }

    pub(super) fn reset(&mut self, mpv: &Mpv) -> libmpv2::Result<()> {
        if self.zoom > 0.0 {
            self.zoom = 0.0;
            self.pan = Vec2::ZERO;
            self.apply(mpv)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::click_widgets;

    #[test]
    fn zoom_keeps_the_detail_under_the_pointer() {
        let size = vec2(400.0, 200.0);
        let mut view = View::new(size);
        let anchor = vec2(60.0, -30.0);
        view.adjust(size, 1.0, anchor, Vec2::ZERO);
        assert_eq!(view.pan, vec2(-0.075, 0.075));
        view.adjust(size, 1.0, anchor, Vec2::ZERO);
        let point = (anchor / size + view.pan) * (size * view.zoom.exp2());
        assert!((point - anchor).length() < 0.001);
    }

    #[test]
    fn panning_stops_at_the_edges_and_recenters_on_fit_or_resize() {
        let viewport = vec2(400.0, 200.0);
        let mut view = View::new(vec2(100.0, 200.0));
        view.adjust(viewport, 1.0, Vec2::ZERO, vec2(1000.0, -1000.0));
        assert_eq!(view.pan, vec2(0.0, -0.25));
        view.adjust(vec2(100.0, 800.0), 0.0, Vec2::ZERO, vec2(1000.0, 0.0));
        assert_eq!(view.pan, vec2(0.25, 0.0));
        view.adjust(viewport, -2.0, Vec2::ZERO, Vec2::ZERO);
        assert_eq!(view.pan, Vec2::ZERO);
        assert!(view.zoom.abs() < f32::EPSILON);
    }

    #[test]
    fn zoom_buttons_work_in_the_smallest_preview() {
        let mut view = View::new(vec2(2000.0, 1000.0));
        for (label, expected) in [("+", 0.5), ("+", 1.0), ("−", 0.5), ("Fit", 0.0)] {
            let zoom = click_widgets(vec2(430.0, 108.0), &[label], |ui| {
                view.show(ui, ui.max_rect(), true).then_some(view.zoom)
            });
            assert_eq!(zoom, Some(expected));
        }
    }

    #[test]
    fn dragging_moves_the_zoomed_image_by_the_pointer_delta() {
        let mut view = View::new(vec2(400.0, 200.0));
        view.adjust(view.size, 1.0, Vec2::ZERO, Vec2::ZERO);
        let context = egui::Context::default();
        let start = egui::pos2(150.0, 100.0);
        let movement = vec2(40.0, -20.0);
        for events in [
            vec![egui::Event::PointerMoved(start)],
            vec![egui::Event::PointerButton {
                pos: start,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
            vec![egui::Event::PointerMoved(start + movement)],
        ] {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, view.size)),
                events,
                ..Default::default()
            };
            context
                .run_ui(input, |ui| {
                    view.show(ui, ui.max_rect(), true);
                })
                .drop_without_applying_deltas();
        }
        assert!((view.pan * view.size * 2.0 - movement).length() < 0.001);
    }

    #[test]
    fn image_keys_zoom_pan_and_reset_only_when_enabled() {
        let mut view = View::new(vec2(640.0, 360.0));
        let ctx = egui::Context::default();
        for (key, enabled) in [
            (Key::Plus, false),
            (Key::Plus, true),
            (Key::ArrowRight, true),
            (Key::Num0, true),
        ] {
            let input = egui::RawInput {
                events: vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, view.size)),
                ..Default::default()
            };
            ctx.run_ui(input, |ui| {
                assert_eq!(view.show(ui, ui.max_rect(), enabled), enabled);
            })
            .drop_without_applying_deltas();
            if key == Key::ArrowRight {
                assert!(view.pan.x < 0.0);
            }
        }
        assert_eq!(view.pan, Vec2::ZERO);
        assert!(view.zoom.abs() < f32::EPSILON);
    }
}
