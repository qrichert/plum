//! Compare identical files without leaving the review.

use std::sync::Arc;

use eframe::egui::{
    self, Align2, Button, Color32, FontId, Key, Popup, PopupCloseBehavior, Rect, RichText, Ui,
    UiBuilder, pos2, vec2,
};

use crate::FileAction;
use crate::catalog::{CopyAction, DuplicateTotals, Token, format_size};
use crate::desktop::LibraryUi;
use crate::external::Launcher;
use crate::library::{Command, CopyDirection, CopyMarker, CopyRow, Item, PreparedCopies, Snapshot};
use crate::review::Decision;
use crate::scan::Status;

pub fn is_open(ctx: &egui::Context) -> bool {
    Popup::is_id_open(ctx, popup_id())
}

pub fn close(ctx: &egui::Context) {
    Popup::close_id(ctx, popup_id());
}

/// Show the file details and open a bounded, scrollable page of peers.
pub fn show(
    ui: &mut Ui,
    viewport: Rect,
    state: &Snapshot,
    busy: bool,
    launcher: &mut Launcher,
) -> Option<Command> {
    let item = state.current.as_ref()?;
    let details_origin = viewport.left_bottom() + vec2(20.0, 10.0);
    let label = match state.copy_marker {
        CopyMarker::None => String::new(),
        CopyMarker::Available(1) => "1 duplicate".to_owned(),
        CopyMarker::Available(n) => format!("{n} duplicates"),
        CopyMarker::Reviewing(n) => format!("Reviewing {n}"),
    };
    let width = 126.0;
    let rect = Rect::from_min_size(
        pos2(viewport.right() - 20.0 - width, details_origin.y - 5.0),
        vec2(width, 22.0),
    );
    let has_marker = state.copy_marker != CopyMarker::None;
    let mut details_clip = ui.clip_rect();
    if has_marker {
        details_clip.max.x = details_clip.max.x.min(rect.left() - 8.0);
    }
    ui.painter().with_clip_rect(details_clip).text(
        details_origin,
        Align2::LEFT_TOP,
        &item.details,
        FontId::proportional(12.0),
        crate::desktop::SECONDARY,
    );
    if !has_marker {
        close(ui.ctx());
        return None;
    }

    let mut slot = ui.new_child(
        UiBuilder::new()
            .id_salt(("copies marker", item.token.id, item.token.revision))
            .max_rect(rect),
    );
    let was_open = is_open(ui.ctx());
    if busy && !was_open {
        slot.block_input();
    }
    let ink = Color32::from_rgb(50, 35, 10);
    let badge = Button::new((
        RichText::new(label).strong().color(ink),
        crate::desktop::chevron(ink),
    ))
    .fill(Color32::from_rgb(255, 202, 109))
    .corner_radius(11)
    .wrap_mode(egui::TextWrapMode::Truncate);
    let marker = slot
        .place(rect, badge)
        .on_hover_text("Compare identical files and their paths");
    if was_open && ui.input(|input| input.key_pressed(Key::Escape)) {
        close(ui.ctx());
        marker.request_focus();
        return None;
    }
    let opening = marker.clicked() && !was_open;
    let gap = 4.0;
    let space_above = marker.rect.top() - gap - ui.ctx().content_rect().top();
    let response = Popup::from_toggle_button_response(&marker)
        .id(popup_id())
        .accessible_name("Identical copies")
        .align(egui::RectAlign::TOP_END)
        .gap(gap)
        .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            ui.set_width((viewport.width() - 64.0).min(440.0));
            ui.push_id((item.token.id, item.token.revision), |ui| {
                copy_list(ui, state, item, opening, busy, launcher, space_above)
            })
            .inner
        });
    if opening {
        Some(Command::Copies(item.token, CopyDirection::First))
    } else {
        let command = response.and_then(|popup| popup.inner);
        if matches!(
            command,
            Some(Command::ReviewCopies(_) | Command::EndCopies | Command::ConfirmCopies(..))
        ) {
            marker.request_focus();
        }
        command
    }
}

pub fn show_totals(ui: &mut Ui, totals: DuplicateTotals, count: &str) {
    ui.add(
        egui::Label::new(format!(
            "{count} · {} duplicated",
            format_size(totals.duplicated)
        ))
        .wrap(),
    );
    ui.add(
        egui::Label::new(format!(
            "≈ {} recoverable · Available files in checked folders, last scan",
            format_size(totals.recoverable)
        ))
        .wrap(),
    );
}

fn copy_list(
    ui: &mut Ui,
    state: &Snapshot,
    item: &Item,
    opening: bool,
    busy: bool,
    launcher: &mut Launcher,
    space_above: f32,
) -> Option<Command> {
    let origin = item.token;
    let page = state
        .copies
        .as_ref()
        .filter(|page| !opening && page.origin == origin);
    if let Some(prepared) = page.and_then(|page| page.prepared.as_ref()) {
        // A release must authorize the same preparation that received
        // the press, even when the new batch has the same count.
        return ui
            .push_id(("confirm copy actions", Arc::as_ptr(prepared)), |ui| {
                confirm_copies(ui, item, prepared, busy, state.scanning)
            })
            .inner;
    }
    // The popup remembers the height of the loading message. Give
    // it the full space above the badge on each pass so the list can
    // use whatever remains after the wrapped controls and totals.
    let previous_height = ui.max_rect().height();
    let margins = egui::Frame::popup(ui.style()).total_margin().sum();
    ui.set_max_height((space_above - margins.y).max(0.0));
    let mut command = copy_actions(ui, state, origin, page, busy);
    let Some(page) = page else {
        ui.label("Loading copies…");
        return command;
    };
    show_totals(
        ui,
        page.totals,
        &format!("{} matching paths", page.totals.extra_files + 1),
    );
    if page.previous || page.next {
        ui.horizontal(|ui| {
            for (enabled, label, direction) in [
                (page.previous, "Previous page", CopyDirection::Previous),
                (page.next, "Next page", CopyDirection::Next),
            ] {
                if ui
                    .add_enabled(!busy && command.is_none() && enabled, Button::new(label))
                    .clicked()
                {
                    command = Some(Command::Copies(origin, direction));
                }
            }
        });
    }
    if page.rows.is_empty() {
        ui.label("No other copies on this page.");
        return command;
    }

    ui.separator();
    // At minimum window height let the popup shift down to fit two
    // matches and their Reveal buttons. Keep the header on screen.
    let header = ui.cursor().top() - ui.max_rect().top();
    let remaining = ui.ctx().content_rect().height() - margins.y - header;
    egui::ScrollArea::vertical()
        .id_salt(page.rows.first().map(|row| row.token.id))
        .min_scrolled_height(remaining.clamp(0.0, 150.0))
        .auto_shrink([false, true])
        .show(ui, |ui| {
            for (index, row) in page.rows.iter().enumerate() {
                if index > 0 {
                    ui.separator();
                }
                // A late release must still refer to the displayed
                // file revision, even if a scan updates this page.
                ui.push_id((row.token.id, row.token.revision, &row.path), |ui| {
                    if let Some(selected) =
                        copy_row(ui, row, origin, busy || command.is_some(), launcher)
                    {
                        command = Some(selected);
                    }
                });
            }
        });
    // Egui anchors the top using the previous height. Reposition
    // before painting so freshly loaded rows never cover the badge.
    if command.is_none()
        && !ui.is_sizing_pass()
        && (ui.min_rect().height() - previous_height).abs() >= 1.0
    {
        ui.ctx()
            .request_discard("Anchor resized copies above the badge");
    }
    command
}

fn copy_actions(
    ui: &mut Ui,
    state: &Snapshot,
    origin: Token,
    page: Option<&crate::library::CopyPage>,
    busy: bool,
) -> Option<Command> {
    let mut command = None;
    let reviewable = page.is_some_and(|page| {
        page.next
            || page.previous
            || page.rows.iter().any(|row| {
                matches!(row.status, Status::Online | Status::Uncertain)
                    && matches!(row.token.decision(), None | Some(Decision::Skip))
            })
    });
    ui.horizontal_wrapped(|ui| {
        if matches!(state.copy_marker, CopyMarker::Reviewing(_)) {
            if ui
                .add_enabled(!busy, Button::new("End copies review"))
                .clicked()
            {
                command = Some(Command::EndCopies);
                ui.close();
            }
        } else if ui
            .add_enabled(!busy && reviewable, Button::new("Review copies next"))
            .on_disabled_hover_text("Review requires an available, undecided copy.")
            .clicked()
        {
            command = Some(Command::ReviewCopies(origin));
            ui.close();
        }
        if page.is_some() {
            for (action, label) in [
                (CopyAction::KeepCurrent, "Keep this one, delete others…"),
                (CopyAction::DeleteAll, "Delete all copies…"),
            ] {
                if ui
                    .add_enabled(
                        !busy && !state.scanning && command.is_none(),
                        Button::new(label).wrap_mode(egui::TextWrapMode::Extend),
                    )
                    .clicked()
                {
                    command = Some(Command::PrepareCopies(origin, action));
                }
            }
        }
    });

    command
}

fn confirm_copies(
    ui: &mut Ui,
    item: &Item,
    prepared: &Arc<PreparedCopies>,
    busy: bool,
    scanning: bool,
) -> Option<Command> {
    let all = prepared.action == CopyAction::DeleteAll;
    let count = prepared.peers.len() + usize::from(all);
    let label = if all {
        "Delete all copies"
    } else {
        "Keep this one, delete others"
    };
    if count == 0 {
        ui.heading("No available copies to delete");
        ui.label("Current file");
    } else {
        let noun = if count == 1 { "copy" } else { "copies" };
        ui.heading(format!("Mark {count} {noun} for deletion?"));
        ui.label(if all {
            "Includes this file"
        } else {
            "Keep this file"
        });
    }
    egui::ScrollArea::vertical()
        .max_height((ui.ctx().content_rect().height() * 0.25).min(100.0))
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.add(egui::Label::new(item.path.display().to_string()).wrap());
        });
    if all {
        let noun = if prepared.unchanged == 1 {
            "path"
        } else {
            "paths"
        };
        ui.label(format!(
            "{} other {noun} left unchanged",
            prepared.unchanged
        ));
    }
    ui.add(
        egui::Label::new(
            "Only undecided and skipped matches in checked folders qualify. Kept files and hard links are left alone. \
             Deleted files stay on disk until moved to Trash.",
        )
        .wrap(),
    );
    ui.horizontal_wrapped(|ui| {
        if ui.add_enabled(!busy, Button::new("Cancel")).clicked() {
            return Some(Command::Copies(item.token, CopyDirection::First));
        }
        if count > 0
            && ui
                .add_enabled(!busy && !scanning, Button::new(label))
                .clicked()
        {
            ui.close();
            return Some(Command::ConfirmCopies(item.token, Arc::clone(prepared)));
        }
        None
    })
    .inner
}

fn copy_row(
    ui: &mut Ui,
    row: &CopyRow,
    origin: Token,
    busy: bool,
    launcher: &mut Launcher,
) -> Option<Command> {
    let path = row.path.display().to_string();
    ui.add(egui::Label::new(path.as_str()).wrap());
    let decision = match row.token.decision() {
        Some(Decision::Keep) => "Kept",
        Some(Decision::Delete) => "Deleted",
        Some(Decision::Skip) => "Skipped",
        None => "Undecided",
    };
    let availability = match row.status {
        Status::Online => "Available",
        Status::Uncertain => "Available · No stable file IDs",
        Status::Offline => "Offline · Last seen",
        Status::Unreadable => "Unreadable · Last seen",
        Status::Replaced => "File or folder changed · Last seen",
        Status::WrongVolume => "Different drive here · Last seen",
        Status::Excluded => "Outside current folder rules · Last seen",
    };
    let link = if row.hard_link { " · Hard link" } else { "" };
    ui.add(
        egui::Label::new(RichText::new(format!("{decision} · {availability}{link}")).weak()).wrap(),
    );
    if matches!(row.status, Status::Online | Status::Uncertain) {
        let reveal = ui
            .add_enabled(
                !busy && !launcher.pending(),
                Button::new(FileAction::Reveal.label()),
            )
            .accessible_name(format!("{} · {path}", FileAction::Reveal.label()));
        if reveal.gained_focus() {
            reveal.scroll_to_me(None);
        }
        if reveal.clicked() {
            let request = launcher.request(ui.ctx(), FileAction::Reveal, &row.path)?;
            return Some(Command::RevealCopy {
                origin,
                token: row.token,
                request,
            });
        }
    }
    None
}

fn popup_id() -> egui::Id {
    egui::Id::unique("review copies")
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::catalog::{Catalog, Sort};
    use crate::identity::Observation;
    use crate::library::{CopyPage, Page};
    use crate::test_support::{Fixture, click_widgets};

    #[test]
    fn one_duplicate_opens_the_same_comparison() {
        let mut state = snapshot();
        state.copy_marker = CopyMarker::Available(1);
        let mut launcher = Launcher::new();
        let action = click_widgets(vec2(430.0, 360.0), &["1 duplicate"], |ui| {
            let viewport = preview(ui, state.current.as_ref().unwrap());
            show(ui, viewport, &state, false, &mut launcher)
        });
        assert!(matches!(
            action,
            Some(Command::Copies(_, CopyDirection::First))
        ));
    }

    #[test]
    fn marker_loads_the_current_revision_without_hiding_file_controls() {
        let mut state = snapshot();
        let origin = state.current.as_ref().unwrap();
        for size in [vec2(430.0, 360.0), vec2(900.0, 680.0)] {
            let mut launcher = Launcher::new();
            let command = click_widgets(size, &["67 duplicates"], |ui| {
                let viewport = preview(ui, origin);
                let mut failed = ui.new_child(UiBuilder::new().max_rect(viewport));
                assert!(crate::failed_preview(&mut failed, "Damaged media", true).is_none());
                show(ui, viewport, &state, false, &mut launcher)
            });
            assert!(matches!(
                command,
                Some(Command::Copies(token, CopyDirection::First)) if token == origin.token
            ));

            let frame = egui::Context::default().run_ui(input(size, vec![]), |ui| {
                let viewport = preview(ui, origin);
                show(ui, viewport, &state, false, &mut launcher);
            });
            let label = |text| {
                frame
                    .shapes
                    .iter()
                    .find_map(|clipped| {
                        if let egui::Shape::Text(shape) = &clipped.shape
                            && shape.galley.text() == text
                        {
                            return Some(Rect::from_min_size(shape.pos, shape.galley.size()));
                        }
                        None
                    })
                    .unwrap()
            };
            let marker = label("67 duplicates");
            let details = label(&origin.details);
            let path = label(origin.path.to_str().unwrap());
            let file = label("File");
            assert!(details.right() < marker.left());
            assert!(marker.bottom() < path.top());
            assert!(path.right() < file.left());
            frame.drop_without_applying_deltas();
        }
        state.copy_marker = CopyMarker::Reviewing(67);
        let origin = state.current.as_mut().unwrap();
        origin.details = "9223372.0 TB   ·   Modified 2262-04-11 23:47".into();
        let frame = egui::Context::default().run_ui(input(vec2(430.0, 360.0), vec![]), |ui| {
            let viewport = preview(ui, state.current.as_ref().unwrap());
            show(ui, viewport, &state, false, &mut Launcher::new());
        });
        let details = frame
            .shapes
            .iter()
            .find_map(|clipped| {
                if let egui::Shape::Text(text) = &clipped.shape
                    && text.galley.text() == state.current.as_ref().unwrap().details
                {
                    return Some((text.pos.x + text.galley.size().x, clipped.clip_rect.right()));
                }
                None
            })
            .unwrap();
        assert!(
            details.0 <= details.1,
            "The size and date must fit: {details:?}"
        );
        frame.drop_without_applying_deltas();
    }

    #[test]
    fn copy_page_commands_use_the_displayed_origin() {
        let mut state = snapshot();
        let origin = state.copies.as_ref().unwrap().origin;
        let command = click_in_popup(&state, false, "Next page");
        assert!(matches!(
            command,
            Some(Command::Copies(token, CopyDirection::Next)) if token == origin
        ));
        let command = click_in_popup(&state, false, "Review copies next");
        assert!(matches!(command, Some(Command::ReviewCopies(token)) if token == origin));

        state.copy_marker = CopyMarker::Reviewing(67);
        assert!(matches!(
            click_in_popup(&state, false, "End copies review"),
            Some(Command::EndCopies)
        ));
    }

    #[test]
    fn keeping_one_copy_checks_the_group_only_when_idle() {
        let mut state = snapshot();
        let origin = state.current.as_ref().unwrap().token;
        let label = "Keep this one, delete others…";
        assert!(matches!(
            click_in_popup(&state, false, label),
            Some(Command::PrepareCopies(token, CopyAction::KeepCurrent)) if token == origin
        ));
        assert!(click_in_popup(&state, true, label).is_none());
        state.scanning = true;
        assert!(click_in_popup(&state, false, label).is_none());
    }

    #[test]
    fn confirming_uses_the_prepared_tokens_and_shows_the_deferred_effect() {
        let mut state = snapshot();
        let item = state.current.as_mut().unwrap();
        item.path = item
            .path
            .parent()
            .unwrap()
            .join("Directory/".repeat(90))
            .join("Original.jpg");
        let page = state.copies.as_mut().unwrap();
        let prepared = Arc::new(PreparedCopies {
            action: CopyAction::KeepCurrent,
            peers: vec![page.rows[1].token],
            unchanged: 0,
        });
        page.prepared = Some(Arc::clone(&prepared));
        let origin = state.current.as_ref().unwrap();
        let frame = draw_open_popup(&state);
        for label in [
            "Mark 1 copy for deletion?",
            "Keep this file",
            origin.path.to_str().unwrap(),
            "Only undecided and skipped matches in checked folders qualify. Kept files and hard links are left alone. \
             Deleted files stay on disk until moved to Trash.",
            "Keep this one, delete others",
        ] {
            assert!(frame.shapes.iter().any(|shape| matches!(
                &shape.shape,
                egui::Shape::Text(text) if text.galley.text() == label
            )));
        }
        frame.drop_without_applying_deltas();
        assert!(matches!(
            click_in_popup(&state, false, "Keep this one, delete others"),
            Some(Command::ConfirmCopies(token, selection))
                if token == origin.token && Arc::ptr_eq(&selection, &prepared)
        ));
        assert!(click_in_popup(&state, true, "Keep this one, delete others").is_none());
        state.scanning = true;
        assert!(click_in_popup(&state, false, "Keep this one, delete others").is_none());
    }

    #[test]
    fn delete_all_confirms_the_current_file_and_reports_protected_paths() {
        let mut state = snapshot();
        let origin = state.current.as_ref().unwrap().token;
        assert!(matches!(
            click_in_popup(&state, false, "Delete all copies…"),
            Some(Command::PrepareCopies(token, CopyAction::DeleteAll)) if token == origin
        ));
        let page = state.copies.as_mut().unwrap();
        let batch = Arc::new(PreparedCopies {
            action: CopyAction::DeleteAll,
            peers: vec![page.rows[1].token],
            unchanged: 3,
        });
        page.prepared = Some(Arc::clone(&batch));
        let frame = draw_open_popup(&state);
        let shown = [
            "Mark 2 copies for deletion?",
            "Includes this file",
            "3 other paths left unchanged",
        ]
        .iter()
        .all(|label| {
            frame.shapes.iter().any(|shape| {
                matches!(
                    &shape.shape, egui::Shape::Text(text) if text.galley.text() == *label
                )
            })
        });
        frame.drop_without_applying_deltas();
        assert!(shown);
        assert!(matches!(
            click_in_popup(&state, false, "Delete all copies"),
            Some(Command::ConfirmCopies(token, selection))
                if token == origin && Arc::ptr_eq(&selection, &batch)
        ));
    }

    #[test]
    fn empty_preparation_can_only_return_to_the_comparison() {
        let mut state = snapshot();
        state.copies.as_mut().unwrap().prepared = Some(Arc::new(PreparedCopies {
            action: CopyAction::KeepCurrent,
            peers: vec![],
            unchanged: 0,
        }));
        let origin = state.current.as_ref().unwrap().token;
        let frame = draw_open_popup(&state);
        assert!(frame.shapes.iter().any(|shape| matches!(
            &shape.shape,
            egui::Shape::Text(text) if text.galley.text() == "No available copies to delete"
        )));
        assert!(!frame.shapes.iter().any(|shape| matches!(
            &shape.shape,
            egui::Shape::Text(text) if text.galley.text() == "Keep this one, delete others"
        )));
        frame.drop_without_applying_deltas();
        assert!(matches!(
            click_in_popup(&state, false, "Cancel"),
            Some(Command::Copies(token, CopyDirection::First)) if token == origin
        ));
    }

    #[test]
    fn duplicate_list_grows_after_loading_and_tracks_window_height() {
        let mut state = snapshot();
        let mut page = state.copies.take().unwrap();
        let template = page.rows[1].clone();
        page.rows = (1..=32)
            .map(|index| {
                let mut row = template.clone();
                row.token.id = index + 10;
                row.path = format!("Photos/trip/duplicate-{index}.jpg").into();
                row
            })
            .collect();
        let context = egui::Context::default();
        Popup::open_id(&context, popup_id());
        let draw = |state: &Snapshot, height| {
            let size = vec2(900.0, height);
            let mut launcher = Launcher::new();
            let mut render = |ui: &mut Ui| {
                let viewport = preview(ui, state.current.as_ref().unwrap());
                assert!(show(ui, viewport, state, false, &mut launcher).is_none());
            };
            if state.copies.is_none() {
                context
                    .run_ui(input(size, vec![]), &mut render)
                    .drop_without_applying_deltas();
            }
            let mut frame = context.run_ui(input(size, vec![]), render);
            frame.textures_delta.clear();
            let popup = context.memory(|memory| memory.area_rect(popup_id()).unwrap());
            let mut visible = 0;
            let mut actions = false;
            for shape in &frame.shapes {
                if let egui::Shape::Text(text) = &shape.shape {
                    let label = text.galley.text();
                    let rect = Rect::from_min_size(text.pos, text.galley.size());
                    if label.starts_with("Photos/trip/") && shape.clip_rect.contains_rect(rect) {
                        assert!(popup.expand(1.0).contains_rect(rect), "{popup:?} {rect:?}");
                        visible += 1;
                    }
                    if label == "Review copies next" {
                        actions = shape.clip_rect.contains_rect(rect) && popup.contains_rect(rect);
                    }
                    if label == "67 duplicates" {
                        assert!(popup.bottom() <= rect.top(), "{popup:?} overlaps {rect:?}");
                    }
                }
            }
            assert!(actions && popup.top() >= 0.0, "{popup:?}");
            (visible, popup.size())
        };
        draw(&state, 620.0);
        state.copies = Some(page);
        let (small, size) = draw(&state, 620.0);
        let (large, tall) = draw(&state, 1080.0);
        assert!(small > 0 && large > small, "{small} -> {large}");
        assert!((size.x - tall.x).abs() < 1.0);
        assert_eq!(draw(&state, 620.0).0, small);
        state.copies.as_mut().unwrap().rows.truncate(1);
        let (one, compact) = draw(&state, 1080.0);
        assert_eq!(one, 1);
        assert!(compact.y < size.y);
    }

    #[test]
    fn copies_show_totals_for_the_whole_group_at_minimum_width() {
        let state = snapshot();
        let context = egui::Context::default();
        let size = vec2(430.0, 360.0);
        let mut launcher = Launcher::new();
        let mut draw = |ui: &mut Ui| {
            let viewport = preview(ui, state.current.as_ref().unwrap());
            assert!(show(ui, viewport, &state, false, &mut launcher).is_none());
        };
        Popup::open_id(&context, popup_id());
        context
            .run_ui(input(size, vec![]), &mut draw)
            .drop_without_applying_deltas();
        let frame = context.run_ui(input(size, vec![]), draw);
        let copied_path = &state.copies.as_ref().unwrap().rows[1].path;
        for label in [
            "68 matching paths · 37.0 MB duplicated",
            "≈ 1.2 MB recoverable · Available files in checked folders, last scan",
            "Next page",
            copied_path.to_str().unwrap(),
        ] {
            assert!(frame.shapes.iter().any(|shape| matches!(
                &shape.shape,
                egui::Shape::Text(text) if text.galley.text() == label
            )));
        }
        frame.drop_without_applying_deltas();
    }

    #[test]
    fn decided_or_offline_copies_cannot_start_an_empty_review() {
        let mut state = snapshot();
        state.copies.as_mut().unwrap().next = false;
        assert!(click_in_popup(&state, false, "Review copies next").is_none());
    }

    #[test]
    fn reveal_uses_the_clicked_path_and_revision() {
        let state = snapshot();
        let page = state.copies.as_ref().unwrap();
        let row = &page.rows[1];
        let label = format!("{} · {}", FileAction::Reveal.label(), row.path.display());
        assert!(matches!(
            click_in_popup(&state, false, &label),
            Some(Command::RevealCopy { origin, token, request })
                if origin == page.origin && token == row.token && request.path == row.path
        ));
        assert!(click_in_popup(&state, true, &label).is_none());
    }

    #[test]
    fn offline_copies_keep_their_path_and_decision_but_lose_reveal() {
        let state = snapshot();
        let context = egui::Context::default();
        context.enable_accesskit();
        let mut launcher = Launcher::new();
        Popup::open_id(&context, popup_id());
        for _ in 0..2 {
            let output = context.run_ui(input(vec2(430.0, 360.0), vec![]), |ui| {
                let viewport = preview(ui, state.current.as_ref().unwrap());
                show(ui, viewport, &state, false, &mut launcher);
            });
            if let Some(tree) = &output.platform_output.accesskit_update {
                let labels = tree
                    .nodes
                    .iter()
                    .filter_map(|(_, node)| node.label())
                    .collect::<Vec<_>>();
                assert!(!labels.iter().any(|label| {
                    label.starts_with(FileAction::Reveal.label()) && label.ends_with("Archive.jpg")
                }));
            }
            let historical_status = output.shapes.iter().any(|shape| {
                matches!(
                    &shape.shape,
                    egui::Shape::Text(text)
                        if text.galley.text() == "Kept · Offline · Last seen"
                )
            });
            output.drop_without_applying_deltas();
            if historical_status {
                return;
            }
        }
        panic!("The offline copy's historical decision and status are missing");
    }

    #[test]
    fn escape_closes_the_popup_without_reviewing_or_leaving_fullscreen() {
        let state = snapshot();
        let context = egui::Context::default();
        let mut launcher = Launcher::new();
        Popup::open_id(&context, popup_id());
        let size = vec2(430.0, 360.0);
        for key in [Key::D, Key::N, Key::Escape] {
            let event = egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            };
            context
                .run_ui(input(size, vec![event]), |ui| {
                    assert!(crate::review_shortcut(ui, true, false, false).is_none());
                    let viewport = preview(ui, state.current.as_ref().unwrap());
                    assert!(show(ui, viewport, &state, false, &mut launcher).is_none());
                })
                .drop_without_applying_deltas();
            assert_eq!(is_open(&context), key != Key::Escape);
        }
    }

    #[test]
    fn a_reveal_pressed_before_a_revision_change_cannot_target_the_new_file() {
        for changed in [false, true] {
            let mut state = snapshot();
            let context = egui::Context::default();
            let mut launcher = Launcher::new();
            Popup::open_id(&context, popup_id());
            let size = vec2(430.0, 360.0);
            let mut draw = |ui: &mut Ui, state: &Snapshot| {
                let viewport = preview(ui, state.current.as_ref().unwrap());
                show(ui, viewport, state, false, &mut launcher)
            };
            context
                .run_ui(input(size, vec![]), |ui| {
                    assert!(draw(ui, &state).is_none());
                })
                .drop_without_applying_deltas();
            let output = context.run_ui(input(size, vec![]), |ui| {
                assert!(draw(ui, &state).is_none());
            });
            let pointer = output
                .shapes
                .iter()
                .find_map(|shape| {
                    if let egui::Shape::Text(text) = &shape.shape
                        && text.galley.text() == FileAction::Reveal.label()
                        && shape.clip_rect.contains(text.pos)
                    {
                        return Some(text.pos + text.galley.size() * 0.5);
                    }
                    None
                })
                .unwrap();
            output.drop_without_applying_deltas();
            let button = |pressed| egui::Event::PointerButton {
                pos: pointer,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            context
                .run_ui(
                    input(size, vec![egui::Event::PointerMoved(pointer), button(true)]),
                    |ui| assert!(draw(ui, &state).is_none()),
                )
                .drop_without_applying_deltas();
            if changed {
                state.copies.as_mut().unwrap().rows[1].token.revision += 1;
            }
            context
                .run_ui(input(size, vec![button(false)]), |ui| {
                    assert_eq!(
                        matches!(draw(ui, &state), Some(Command::RevealCopy { .. })),
                        !changed
                    );
                })
                .drop_without_applying_deltas();
        }
    }

    fn click_in_popup(state: &Snapshot, busy: bool, label: &str) -> Option<Command> {
        let mut launcher = Launcher::new();
        let mut opened = false;
        let marker = if matches!(state.copy_marker, CopyMarker::Reviewing(_)) {
            "Reviewing 67"
        } else {
            "67 duplicates"
        };
        click_widgets(vec2(430.0, 360.0), &[marker, label], |ui| {
            let viewport = preview(ui, state.current.as_ref().unwrap());
            match show(ui, viewport, state, opened && busy, &mut launcher) {
                Some(Command::Copies(_, CopyDirection::First)) if !opened => {
                    opened = true;
                    None
                }
                command => command,
            }
        })
    }

    fn draw_open_popup(state: &Snapshot) -> egui::FullOutput {
        let context = egui::Context::default();
        let size = vec2(430.0, 360.0);
        let mut launcher = Launcher::new();
        let mut draw = |ui: &mut Ui| {
            let viewport = preview(ui, state.current.as_ref().unwrap());
            assert!(show(ui, viewport, state, false, &mut launcher).is_none());
        };
        Popup::open_id(&context, popup_id());
        context
            .run_ui(input(size, vec![]), &mut draw)
            .drop_without_applying_deltas();
        context.run_ui(input(size, vec![]), draw)
    }

    fn preview(ui: &mut Ui, origin: &Item) -> Rect {
        let (mut viewport, _) = crate::show_path(
            ui,
            ui.max_rect(),
            &origin.path,
            Some((origin.token.id, origin.token.revision)),
            true,
        );
        viewport.max.y -= crate::DETAILS_HEIGHT;
        viewport
    }

    fn snapshot() -> Snapshot {
        let fixture = Fixture::new();
        let mut catalog = Catalog::open(&fixture.database()).unwrap();
        catalog
            .add(std::slice::from_ref(&fixture.0), false)
            .unwrap();
        let [archive, copy, origin] = ["Archive.jpg", "Copy.jpg", "Original.jpg"].map(|name| {
            let path = fixture.0.join(name);
            fs::write(&path, []).unwrap();
            catalog.merge(&[Observation::read(&path).unwrap()]).unwrap();
            let candidate = catalog
                .next_candidate(Sort::Path, None, false)
                .unwrap()
                .unwrap();
            catalog.decide(candidate, Decision::Keep).unwrap();
            Item {
                token: catalog.current(candidate.id).unwrap().unwrap(),
                path,
                details: "1.5 GB   ·   Modified 2026-12-27 14:29".into(),
            }
        });
        let origin_token = origin.token;
        Snapshot {
            page: Page::Review,
            copy_marker: CopyMarker::Available(67),
            current: Some(origin),
            copies: Some(CopyPage {
                origin: origin_token,
                previous: false,
                next: true,
                prepared: None,
                totals: DuplicateTotals {
                    extra_files: 67,
                    duplicated: 37_000_000,
                    recoverable: 1_200_000,
                },
                rows: vec![
                    CopyRow {
                        token: archive.token,
                        path: archive.path,
                        status: Status::Offline,
                        hard_link: false,
                    },
                    CopyRow {
                        token: copy.token,
                        path: copy.path,
                        status: Status::Uncertain,
                        hard_link: true,
                    },
                ],
            }),
            ..Snapshot::default()
        }
    }

    fn input(size: egui::Vec2, events: Vec<egui::Event>) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, size)),
            events,
            ..egui::RawInput::default()
        }
    }
}
