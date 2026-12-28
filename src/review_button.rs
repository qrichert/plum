//! Give review decisions a raised surface and stable click targets.

use eframe::egui::{
    self, Align2, Color32, ColorImage, FontId, Rect, Response, Role, Sense, StrokeKind,
    TextureHandle, Ui, WidgetInfo, epaint::RectShape, pos2, vec2,
};

use crate::{Action, Decision};

pub struct Buttons {
    highlight: TextureHandle,
    glow: Option<TextureHandle>,
}

impl Buttons {
    pub fn new(ctx: &egui::Context) -> Self {
        Self::with_motion(ctx, motion_enabled())
    }

    fn with_motion(ctx: &egui::Context, motion: bool) -> Self {
        // PERF: Share both masks across all buttons. Moving the
        // pointer only changes the texture coordinates.
        Self {
            highlight: ctx.load_texture("Button edges", highlights(), egui::TextureOptions::LINEAR),
            glow: motion
                .then(|| ctx.load_texture("Button glow", glow(), egui::TextureOptions::LINEAR)),
        }
    }

    pub fn show(
        &self,
        ui: &mut Ui,
        rect: Rect,
        label: &str,
        command: Action,
        enabled: bool,
    ) -> Response {
        let mut slot = ui.new_child(egui::UiBuilder::new().id_salt(label).max_rect(rect));
        if !enabled {
            slot.disable();
        }
        let response = slot.interact(rect, slot.make_persistent_id("action"), Sense::click());
        response.widget_info(|| WidgetInfo::labeled(Role::Button, response.enabled(), label));
        let pressed = response.is_pointer_button_down_on();
        let hovered = response.hovered();
        // A brief request locks input before the row visibly dims.
        // Undo still needs its own disabled palette during that wait.
        let fill = background(command, enabled, hovered, pressed);
        let scale = if self.glow.is_some() && response.enabled() {
            let target = if pressed {
                0.98
            } else if hovered {
                1.015
            } else {
                1.0
            };
            // Keep the response rect fixed as the surface animates.
            ui.ctx()
                .animate_value_with_time(response.id.with("scale"), target, 0.1)
        } else {
            1.0
        };
        let face = Rect::from_center_size(rect.center(), rect.size() * scale);
        let mut painter = slot.painter().clone();
        if !response.enabled() {
            // The disabled palette already includes the dimming.
            painter.set_opacity(1.0);
        }
        let radius = 16;
        painter.rect_filled(face, radius, fill);
        let surface = RectShape::filled(face, radius, Color32::WHITE);
        painter.add(surface.clone().with_texture(
            self.highlight.id(),
            Rect::from_min_max(egui::Pos2::ZERO, pos2(1.0, 1.0)),
        ));
        if let Some(texture) = &self.glow
            && let Some(pointer) = response.hover_pos()
        {
            // Fade to transparent at 70% of the farthest corner.
            let half = face.size() * 0.5;
            let radius = (half + (pointer - face.center()).abs()).length() * 0.7;
            let center = pos2(0.5, 0.5) + (face.center() - pointer) / (radius * 2.0);
            let uv = Rect::from_center_size(center, half / radius);
            painter.add(surface.with_texture(texture.id(), uv));
        }
        painter.rect_stroke(
            face,
            radius,
            (1.0, Color32::from_white_alpha(0x26)),
            StrokeKind::Inside,
        );
        if response.has_focus() {
            painter.rect_stroke(
                face.expand(2.0),
                18,
                (2.0, Color32::from_rgb(99, 175, 255)),
                StrokeKind::Outside,
            );
        }
        let ink = if enabled {
            Color32::WHITE
        } else {
            Color32::from_gray(171)
        };
        painter.text(
            face.center(),
            Align2::CENTER_CENTER,
            label,
            FontId::proportional(14.0 * scale),
            ink,
        );
        response
    }
}

fn background(command: Action, enabled: bool, hovered: bool, pressed: bool) -> Color32 {
    if matches!(command, Action::Decide(Decision::Keep)) {
        return if !enabled {
            Color32::from_rgb(16, 88, 35)
        } else if pressed {
            Color32::from_rgb(46, 154, 64)
        } else if hovered {
            Color32::from_rgb(41, 144, 59)
        } else {
            Color32::from_rgb(35, 134, 54)
        };
    }
    let base = if matches!(command, Action::Decide(Decision::Delete)) {
        Color32::from_rgb(137, 47, 60)
    } else {
        Color32::from_gray(56)
    };
    if !enabled {
        base.gamma_multiply(0.6)
    } else if pressed {
        base.lerp_to_gamma(Color32::WHITE, 0.12)
    } else if hovered {
        base.lerp_to_gamma(Color32::WHITE, 0.06)
    } else {
        base
    }
}

fn highlights() -> ColorImage {
    // At 2x density each edge fades across four points. The upper
    // left catches light and the lower right falls into shade.
    let mut image = ColorImage::filled([236, 64], Color32::TRANSPARENT);
    let fade = |distance: usize| {
        [1.0, 0.8, 0.6, 0.4, 0.3, 0.2, 0.1, 0.05]
            .get(distance)
            .copied()
            .unwrap_or(0.0)
    };
    for y in 0..64 {
        for x in 0..236 {
            let light = 26.0 * fade(y) + 20.0 * fade(x);
            let shade = 15.0 * fade(63 - y) + 10.0 * fade(235 - x);
            image[(x, y)] = if light > shade {
                Color32::WHITE.gamma_multiply((light - shade) / 255.0)
            } else {
                Color32::BLACK.gamma_multiply((shade - light) / 255.0)
            };
        }
    }
    image
}

fn glow() -> ColorImage {
    // A soft 9% glow centered on the pointer, clipped to the pill.
    let mut image = ColorImage::filled([65, 65], Color32::TRANSPARENT);
    for y in 0_u16..=64 {
        for x in 0_u16..=64 {
            let distance = (vec2(f32::from(x), f32::from(y)) - vec2(32.0, 32.0)).length();
            let opacity = (1.0 - distance / 32.0).max(0.0) * 0.09;
            image[(usize::from(x), usize::from(y))] = Color32::WHITE.gamma_multiply(opacity);
        }
    }
    image
}

#[cfg(target_os = "macos")]
fn motion_enabled() -> bool {
    !objc2_app_kit::NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion()
}

#[cfg(windows)]
fn motion_enabled() -> bool {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SPI_GETCLIENTAREAANIMATION, SystemParametersInfoW,
    };
    let mut enabled = 0_i32;
    // SAFETY: This read-only action writes one BOOL into a live i32.
    let known = unsafe {
        SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, (&raw mut enabled).cast(), 0)
    };
    known != 0 && enabled != 0
}

#[cfg(not(any(windows, target_os = "macos")))]
fn motion_enabled() -> bool {
    use std::process::Command;
    if std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|desktop| desktop.contains("KDE")) {
        for tool in ["kreadconfig6", "kreadconfig5"] {
            if let Ok(result) = Command::new(tool)
                .args([
                    "--file",
                    "kdeglobals",
                    "--group",
                    "KDE",
                    "--key",
                    "AnimationDurationFactor",
                    "--default",
                    "1",
                ])
                .output()
                && result.status.success()
            {
                return String::from_utf8_lossy(&result.stdout).trim() != "0";
            }
        }
        return false;
    }
    Command::new("gsettings")
        .args(["get", "org.gnome.desktop.interface", "enable-animations"])
        .output()
        .is_ok_and(|result| result.status.success() && result.stdout == b"true\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::click_widgets;

    #[test]
    fn only_keep_uses_the_primary_palette() {
        for (enabled, hovered, pressed, fill) in [
            (true, false, false, [35, 134, 54]),
            (true, true, false, [41, 144, 59]),
            (true, true, true, [46, 154, 64]),
            (false, true, true, [16, 88, 35]),
        ] {
            for action in [
                Action::Undo,
                Action::Decide(Decision::Delete),
                Action::Decide(Decision::Skip),
                Action::Decide(Decision::Keep),
            ] {
                let color = background(action, enabled, hovered, pressed);
                assert_eq!(
                    color.to_array()[..3] == fill,
                    matches!(action, Action::Decide(Decision::Keep))
                );
            }
        }
    }

    #[test]
    fn disabled_undo_stays_visible_and_rejects_keyboard_activation() {
        for enabled in [false, true] {
            let mut buttons = None;
            let result = click_widgets(vec2(94.0, 32.0), &["Undo    U"], |ui| {
                let buttons = buttons.get_or_insert_with(|| Buttons::with_motion(ui.ctx(), false));
                buttons
                    .show(ui, ui.max_rect(), "Undo    U", Action::Undo, enabled)
                    .clicked()
                    .then_some(())
            });
            assert_eq!(result.is_some(), enabled);
        }
    }

    #[test]
    fn pointer_feedback_does_not_move_the_hit_target() {
        let rect = Rect::from_min_size(pos2(4.0, 4.0), vec2(94.0, 32.0));
        for motion in [false, true] {
            let ctx = egui::Context::default();
            let buttons = Buttons::with_motion(&ctx, motion);
            for (step, events) in [
                vec![],
                vec![egui::Event::PointerMoved(rect.center())],
                vec![],
                vec![egui::Event::PointerButton {
                    pos: rect.center(),
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                }],
                vec![],
            ]
            .into_iter()
            .enumerate()
            {
                let input = egui::RawInput {
                    events,
                    time: Some(f64::from(u32::try_from(step).unwrap())),
                    ..Default::default()
                };
                let frame = ctx.run_ui(input, |ui| {
                    let response =
                        buttons.show(ui, rect, "Keep    K", Action::Decide(Decision::Keep), true);
                    assert_eq!(response.rect, rect);
                });
                let face = frame
                    .shapes
                    .iter()
                    .find_map(|s| match &s.shape {
                        egui::Shape::Rect(r) if r.fill.g() > r.fill.r() => Some(r.rect),
                        _ => None,
                    })
                    .unwrap();
                if !motion {
                    assert_eq!(face, rect);
                } else if step == 2 {
                    assert!(face.width() > rect.width());
                } else if step == 4 {
                    assert!(face.width() < rect.width());
                }
                frame.drop_without_applying_deltas();
            }
        }
    }
}
