use eframe::egui::{self, Button, Key, Popup, PopupCloseBehavior, RectAlign, TextEdit, Ui};

use super::WARNING;
use crate::catalog::ReviewFilters;
use crate::desktop::LibraryUi;
use crate::scan::MediaKind;

#[derive(Clone)]
struct Draft {
    applied: ReviewFilters,
    kind: Option<MediaKind>,
    minimum: String,
    maximum: String,
    duplicates_only: bool,
    restore_focus: bool,
    error: Option<&'static str>,
}

pub fn is_open(ctx: &egui::Context) -> bool {
    Popup::is_id_open(ctx, popup_id())
}

pub(super) fn close(ctx: &egui::Context) {
    Popup::close_id(ctx, popup_id());
    ctx.data_mut(|data| data.remove::<Draft>(draft_id()));
}

pub(super) fn show(ui: &mut Ui, current: ReviewFilters, busy: bool) -> Option<ReviewFilters> {
    let active = current != ReviewFilters::default();
    let label = if active { "Filters active" } else { "Filters" };
    let trigger = ui.add_ready(
        busy,
        true,
        Button::new(label).selected(active).corner_radius(6),
    );
    let was_open = is_open(ui.ctx());
    if !was_open && !trigger.clicked() {
        return None;
    }

    let mut draft = ui
        .ctx()
        .data(|data| data.get_temp(draft_id()))
        .filter(|_| was_open)
        .unwrap_or_else(|| Draft {
            applied: current,
            kind: current.kind,
            minimum: current.minimum_mb(),
            maximum: current.maximum_mb(),
            duplicates_only: current.duplicates_only,
            restore_focus: !trigger.clicked_by(egui::PointerButton::Primary),
            error: None,
        });
    let cancel = was_open && ui.input(|input| input.key_pressed(Key::Escape));
    let mut submitted = None;
    if !cancel {
        submitted = Popup::from_toggle_button_response(&trigger)
            .id(popup_id())
            .accessible_name("Review filters")
            .align(RectAlign::BOTTOM_END)
            .gap(4.0)
            .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| form(ui, &mut draft, !was_open))
            .and_then(|popup| popup.inner);
        // Clicking the trigger can close the popup before the text
        // fields receive a focus-loss event.
        if was_open && !is_open(ui.ctx()) && submitted.is_none() {
            submitted = draft.filters().ok();
        }
    }
    // The latest submission can still be in the worker's queue.
    // Toggling back to the snapshot value must send another change.
    let submitted = submitted.filter(|filters| *filters != draft.applied);
    if let Some(filters) = submitted {
        draft.applied = filters;
    }
    if cancel || !is_open(ui.ctx()) {
        close(ui.ctx());
        // After a pointer click, Space should control playback.
        // Keyboard users return to their place in the tab order.
        if draft.restore_focus {
            trigger.request_focus();
        } else {
            ui.memory_mut(egui::Memory::stop_text_input);
        }
    } else {
        ui.ctx()
            .data_mut(|data| data.insert_temp(draft_id(), draft));
    }
    submitted
}

fn form(ui: &mut Ui, draft: &mut Draft, opening: bool) -> Option<ReviewFilters> {
    ui.set_width(230.0);
    ui.label("Media type");
    let before = (draft.kind, draft.duplicates_only);
    ui.horizontal(|ui| {
        ui.radio_value(&mut draft.kind, None, "Both");
        ui.radio_value(&mut draft.kind, Some(MediaKind::Image), "Images");
        ui.radio_value(&mut draft.kind, Some(MediaKind::Video), "Videos");
    });
    let minimum = size_field(ui, "Minimum (MB)", "No minimum", &mut draft.minimum);
    let maximum = size_field(ui, "Maximum (MB)", "No maximum", &mut draft.maximum);
    ui.checkbox(&mut draft.duplicates_only, "Duplicates only");
    let clear = ui.button("Clear filters");
    if opening {
        minimum.request_focus();
        return None;
    }
    if clear.clicked() {
        ui.close();
        return Some(ReviewFilters::default());
    }

    let toggled = before != (draft.kind, draft.duplicates_only);
    let enter = !toggled && ui.input(|input| input.key_pressed(Key::Enter));
    let apply = toggled || enter || minimum.lost_focus() || maximum.lost_focus();
    if !apply && draft.error.is_none() {
        return None;
    }
    match draft.filters() {
        Ok(filters) => {
            draft.error = None;
            if enter {
                ui.close();
            }
            apply.then_some(filters)
        }
        Err(error) => {
            draft.error = Some(error);
            ui.colored_label(WARNING, error);
            // Invalid size edits must not block an independent
            // toggle or overwrite the last valid size bounds.
            let mut filters = draft.applied;
            filters.kind = draft.kind;
            filters.duplicates_only = draft.duplicates_only;
            toggled.then_some(filters)
        }
    }
}

impl Draft {
    fn filters(&self) -> Result<ReviewFilters, &'static str> {
        ReviewFilters::parse(
            self.kind,
            &self.minimum,
            &self.maximum,
            self.duplicates_only,
        )
    }
}

fn size_field(ui: &mut Ui, label: &str, hint: &str, value: &mut String) -> egui::Response {
    let label = ui.label(label);
    ui.add(
        TextEdit::singleline(value)
            .hint_text(hint.to_owned())
            .desired_width(150.0)
            .return_key(None),
    )
    .labelled_by(label.id)
}

fn popup_id() -> egui::Id {
    egui::Id::unique("review filters")
}

fn draft_id() -> egui::Id {
    popup_id().with("draft")
}
