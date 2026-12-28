//! Select rejected files across pages and inspect the chosen paths.

use std::path::Path;

use eframe::egui::{self, Button, Checkbox, Event, Id, Key, Modal, RichText, TextWrapMode, Ui};

use super::{SECONDARY, WARNING};
use crate::catalog::{Rejection, Saved, Selection, Totals, Warnings, format_size};
use crate::desktop::LibraryUi;
use crate::library::{Command, Inspection, Page, Snapshot};

const CONFIRMATION: &str = "trash confirmation";

enum ModalAction {
    Cancel,
    Move,
}

pub(super) fn confirming(ui: &Ui, state: &Snapshot) -> bool {
    let active = match state.inspection {
        Some(Inspection::Ready { id, direct, .. })
            if state.page == Page::Rejected
                && state.selection.selected > 0
                && crate::trash::available() =>
        {
            Some((id, direct))
        }
        _ => None,
    };
    ui.data_mut(|data| {
        let opened = data.get_temp::<u64>(Id::unique(CONFIRMATION));
        if opened != active.map(|(id, _)| id) {
            data.remove::<u64>(Id::unique(CONFIRMATION));
        }
        active.is_some_and(|(id, direct)| direct || opened == Some(id))
    })
}

/// Return whether the list is ready to draw below the controls.
pub(super) fn header(
    ui: &mut Ui,
    state: &Snapshot,
    busy: bool,
    confirming: bool,
    refresh: &egui::Response,
    command: &mut Option<Command>,
) -> bool {
    // Holding Escape must not close multiple levels of the UI.
    ui.input_mut(|input| {
        input.events.retain(|event| {
            !matches!(
                event,
                Event::Key {
                    key: Key::Escape,
                    repeat: true,
                    ..
                }
            )
        });
    });
    let inspecting = state.inspection.is_some();
    let id = ui.make_persistent_id("inspecting");
    let (changed, from_direct) = ui.data_mut(|data| {
        let previous = data.get_temp::<Option<Inspection>>(id).flatten();
        data.insert_temp(id, state.inspection);
        (
            previous.is_some() != inspecting,
            matches!(previous, Some(Inspection::Ready { direct: true, .. })),
        )
    });
    let totals = state.selection;
    if let Some(Inspection::Moving {
        total,
        moved,
        failed,
    }) = state.inspection
    {
        ui.heading("Moving to Trash");
        ui.horizontal_wrapped(|ui| {
            ui.label(format!("{moved} moved · {failed} failed · {total} total"));
            if ui
                .add_enabled(!busy, Button::new("Stop after this file"))
                .clicked()
            {
                *command = Some(Command::StopTrash);
            }
        });
        return false;
    }

    if let Some(inspection) = state.inspection {
        return inspection_controls(ui, inspection, totals, busy, confirming, changed, command);
    }

    if changed && totals.chosen() == 0 {
        refresh.request_focus();
    }
    selection_heading(ui, state);
    if state.scanning {
        ui.label("Selection will be available when scanning finishes.");
    } else if totals.count > 0 {
        ui.horizontal_wrapped(|ui| {
            let all = totals.chosen() == totals.count;
            if ui
                .add_ready(busy, !all, Button::new("Select all"))
                .clicked()
            {
                *command = Some(Command::Select(Selection::All, true));
            }
            let enabled = totals.chosen() > 0;
            if ui.add_ready(busy, enabled, Button::new("Clear")).clicked() {
                *command = Some(Command::Select(Selection::All, false));
            }
            if ui
                .add_ready(busy, enabled, Button::new("Unmark selected"))
                .clicked()
            {
                *command = Some(Command::UnmarkSelected);
            }
            let enabled = enabled && totals.blocked == 0;
            let inspect = ui.add_ready(busy, enabled, Button::new("Inspect selection"));
            if changed && !busy && enabled && !from_direct {
                inspect.request_focus();
            }
            if inspect.clicked() {
                *command = Some(Command::Inspect);
            }
            if crate::trash::available() {
                let trash = ui.add_ready(busy, enabled, Button::new("Move to Trash…"));
                if changed && !busy && enabled && from_direct {
                    trash.request_focus();
                }
                if fresh_click(ui, &trash) {
                    *command = Some(Command::PrepareTrash);
                }
            }
        });
    }
    true
}

fn selection_heading(ui: &mut Ui, state: &Snapshot) {
    let totals = state.selection;
    ui.horizontal_wrapped(|ui| {
        ui.heading("Deleted files");
        ui.label(RichText::new("Still on disk").color(SECONDARY));
        if !state.scanning && totals.count > 0 {
            if totals.blocked > 0 {
                ui.label(format!(
                    "{} selected · {}",
                    totals.chosen(),
                    format_size(totals.selected_bytes + totals.blocked_bytes)
                ));
                ui.label(
                    RichText::new(format!(
                        "{} ineligible for Trash · Deselect to inspect or move the rest.",
                        totals.blocked
                    ))
                    .color(WARNING),
                );
            } else if totals.selected > 0 {
                ui.label(selected_size(totals));
            } else {
                ui.label(format!(
                    "{} of {} eligible for Trash",
                    totals.eligible, totals.count
                ));
            }
        }
    });
    if let Some(report) = state.trash_report {
        let unattempted = report.total - report.moved - report.failed;
        ui.add(
            egui::Label::new(format!(
                "{} moved to Trash · {} failed · {unattempted} not attempted",
                report.moved, report.failed,
            ))
            .wrap(),
        );
    }
}

fn inspection_controls(
    ui: &mut Ui,
    inspection: Inspection,
    totals: Totals,
    busy: bool,
    confirming: bool,
    changed: bool,
    command: &mut Option<Command>,
) -> bool {
    if let Inspection::Ready {
        id,
        warnings,
        direct: true,
    } = inspection
        && confirming
    {
        // SECURITY: Require a fresh confirmation after the first
        // display of this inspection, including after an ID change.
        let opening = ui.data_mut(|data| {
            let key = Id::unique(CONFIRMATION);
            let opening = data.get_temp::<u64>(key) != Some(id);
            data.insert_temp(key, id);
            opening
        });
        if let Some(action) = confirmation(ui, id, totals, warnings, busy, opening)
            && !busy
        {
            *command = Some(match action {
                ModalAction::Cancel => Command::CloseInspection,
                ModalAction::Move => Command::MoveToTrash(id),
            });
        }
        return true;
    }
    let checking = matches!(inspection, Inspection::Checking { .. });
    let open = ui
        .horizontal_wrapped(|ui| {
            let label = if checking {
                "Cancel"
            } else {
                "Back to selection"
            };
            let back = ui.add_enabled(!busy && !confirming, Button::new(label));
            if changed {
                back.request_focus();
            }
            let close = back.clicked()
                || (!confirming && !egui::Popup::is_any_open(ui.ctx()) && escape(ui) && !busy);
            if close {
                *command = Some(Command::CloseInspection);
            }
            match inspection {
                Inspection::Checking { checked, total } => {
                    if checked == total {
                        ui.label("Checking remaining copies…");
                    } else {
                        ui.label(format!("Checking files… {checked} of {total}"));
                    }
                    None
                }
                Inspection::Ready { direct, .. } => {
                    ui.heading(selected_size(totals));
                    if !crate::trash::available() {
                        ui.label(RichText::new("System Trash is unavailable.").color(WARNING));
                        return None;
                    }
                    if direct {
                        return None;
                    }
                    Some(ui.add_enabled(
                        !busy && !confirming && !close && totals.selected > 0,
                        Button::new("Move to Trash…"),
                    ))
                }
                Inspection::Moving { .. } => unreachable!(),
            }
        })
        .inner;
    if let Inspection::Ready { id, warnings, .. } = inspection
        && let Some(open) = open
    {
        // The modal keeps the opener disabled on the closing
        // pass. Return focus when the button accepts it again.
        if ui.data_mut(|data| data.remove_temp::<u64>(open.id)) == Some(id) {
            open.request_focus();
        }
        let opening = fresh_click(ui, &open);
        if opening {
            ui.data_mut(|data| data.insert_temp(Id::unique(CONFIRMATION), id));
        }
        if (confirming || opening)
            && let Some(action) = confirmation(ui, id, totals, warnings, busy, opening)
        {
            ui.data_mut(|data| data.remove::<u64>(Id::unique(CONFIRMATION)));
            match action {
                ModalAction::Cancel => {
                    ui.data_mut(|data| data.insert_temp(open.id, id));
                    ui.ctx().request_repaint();
                }
                ModalAction::Move => *command = Some(Command::MoveToTrash(id)),
            }
        }
    }
    !checking
}

fn confirmation(
    ui: &mut Ui,
    id: u64,
    totals: Totals,
    copy_warnings: Warnings,
    busy: bool,
    opening: bool,
) -> Option<ModalAction> {
    let escape = escape(ui);
    let (cancel, confirm) = Modal::new(Id::unique(("confirm move to Trash", id)))
        .show(ui.ctx(), |ui| {
            ui.set_width(340.0);
            let noun = if totals.selected == 1 {
                "file"
            } else {
                "files"
            };
            ui.heading(format!("Move {} {noun} to Trash?", totals.selected));
            let size = format_size(totals.selected_bytes);
            ui.label(if totals.selected_bytes < 1000 {
                size
            } else {
                format!("{size} ({} bytes)", totals.selected_bytes)
            });
            warnings(ui, copy_warnings);
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "Restore files through the system Trash. Plum’s Undo cannot restore them.",
                    )
                    .color(SECONDARY),
                )
                .wrap(),
            );
            ui.horizontal(|ui| {
                let cancel = ui.add_enabled(!busy, Button::new("Cancel"));
                if opening {
                    cancel.request_focus();
                }
                let confirm = ui.add_enabled(!busy && !opening, Button::new("Move to Trash"));
                (fresh_click(ui, &cancel), fresh_click(ui, &confirm))
            })
            .inner
        })
        .inner;
    if escape || (!opening && cancel) {
        Some(ModalAction::Cancel)
    } else if confirm {
        Some(ModalAction::Move)
    } else {
        None
    }
}

fn escape(ui: &Ui) -> bool {
    ui.input_mut(|input| {
        let before = input.events.len();
        input.events.retain(|event| {
            !matches!(
                event,
                Event::Key {
                    key: Key::Escape,
                    pressed: true,
                    ..
                }
            )
        });
        before != input.events.len()
    })
}

fn fresh_click(ui: &Ui, button: &egui::Response) -> bool {
    button.clicked()
        && !button.double_clicked()
        && !button.triple_clicked()
        && !ui.input(|input| {
            input.events.iter().any(|event| {
                matches!(
                    event,
                    Event::Key {
                        key: Key::Enter | Key::Space,
                        pressed: true,
                        repeat: true,
                        ..
                    }
                )
            })
        })
}

pub(super) fn warnings(ui: &mut Ui, warnings: Warnings) {
    ui.add(
        egui::Label::new(
            RichText::new(
                "Copy counts use the last known fingerprints and may include offline files.",
            )
            .color(SECONDARY),
        )
        .wrap(),
    );
    if warnings.all_selected > 0 {
        ui.label(
            RichText::new(format!(
                "All known copies selected in {} duplicate {}.",
                warnings.all_selected,
                if warnings.all_selected == 1 {
                    "group"
                } else {
                    "groups"
                }
            ))
            .strong()
            .color(WARNING),
        );
    }
    if warnings.unverified > 0 {
        ui.add(
            egui::Label::new(
                RichText::new(format!(
                    "No remaining copy verified as available in {} duplicate {}.",
                    warnings.unverified,
                    if warnings.unverified == 1 {
                        "group"
                    } else {
                        "groups"
                    }
                ))
                .strong()
                .color(WARNING),
            )
            .wrap(),
        );
    }
    if warnings.unhashed > 0 {
        ui.label(
            RichText::new(format!("Awaiting fingerprints · {}", warnings.unhashed)).color(WARNING),
        );
    }
    if warnings.excluded > 0 {
        ui.label(
            RichText::new(format!(
                "Left out after verification · {}",
                warnings.excluded
            ))
            .color(WARNING),
        );
    }
}

pub(super) fn group(
    ui: &mut Ui,
    row: &Saved,
    details: &Rejection,
    previous: Option<(&str, Option<&Path>)>,
    busy: bool,
    inspecting: bool,
    command: &mut Option<Command>,
) {
    let Some(parent) = row.file.path.parent() else {
        return;
    };
    if previous == Some((&details.volume, Some(parent))) {
        return;
    }
    if previous.is_none_or(|(volume, _)| volume != details.volume) {
        let drive = group_size(details.drive, inspecting);
        let name = details.mount.as_ref().map_or_else(
            || details.volume.clone(),
            |mount| {
                format!(
                    "{} · {}",
                    mount.display(),
                    details
                        .volume
                        .rsplit(':')
                        .next()
                        .unwrap_or_default()
                        .chars()
                        .take(8)
                        .collect::<String>()
                )
            },
        );
        ui.add(
            egui::Label::new(RichText::new(format!("Drive {name}  ·  {drive}")).strong()).wrap(),
        )
        .on_hover_text(&details.volume);
    }
    let folder = details.folder;
    let path = parent.display();
    let title = format!("{path}  ·  {}", group_size(folder, inspecting));
    ui.scope(|ui| {
        ui.style_mut().wrap_mode = Some(TextWrapMode::Wrap);
        if inspecting {
            ui.label(title);
            return;
        }
        let mut all = folder.chosen() == folder.count;
        let partial = folder.chosen() > 0 && !all;
        let checkbox = ui
            .add_ready(
                busy,
                true,
                Checkbox::new(&mut all, title).indeterminate(partial),
            )
            .accessible_name(format!("Select folder {path}"));
        if checkbox.changed() {
            *command = Some(Command::Select(
                Selection::Folder(row.token, row.file.path.clone()),
                all,
            ));
        }
        if checkbox.gained_focus() {
            checkbox.scroll_to_me(None);
        }
    });
}

pub(super) fn file(
    ui: &mut Ui,
    row: &Saved,
    details: &Rejection,
    busy: bool,
    inspecting: bool,
    command: &mut Option<Command>,
) {
    ui.style_mut().wrap_mode = Some(TextWrapMode::Wrap);
    let path = row.file.path.display().to_string();
    if inspecting {
        ui.label(path);
    } else if let Some(selected) = super::file_checkbox(ui, &path, row.selected, busy, true) {
        *command = Some(Command::Select(
            Selection::File(row.token, row.file.path.clone()),
            selected,
        ));
    }
    ui.label(
        RichText::new(format_size(details.size))
            .size(12.0)
            .color(SECONDARY),
    );
    if let Some(failure) = &details.failure
        && details.issue.as_ref() != Some(failure)
    {
        ui.label(RichText::new(format!("Couldn’t move to Trash · {failure}")).color(WARNING));
    }
    if let Some(issue) = &details.issue {
        ui.label(RichText::new(issue).color(WARNING));
    } else if inspecting {
        match details.copies {
            None => {
                ui.label(RichText::new("Awaiting fingerprint").color(WARNING));
            }
            Some(group) if group.known == 1 => {
                ui.label("No known copies");
            }
            Some(group) => {
                if group.selected == group.known {
                    ui.label(
                        RichText::new(format!(
                            "Group {} · All {} known copies selected",
                            group.group, group.known
                        ))
                        .strong()
                        .color(WARNING),
                    );
                } else {
                    ui.label(format!(
                        "Group {} · {} of {} known copies selected",
                        group.group, group.selected, group.known
                    ));
                }
                if group.outside > 0 {
                    ui.label(
                        RichText::new(format!(
                            "Offline, unchecked or unverified · {}",
                            group.outside
                        ))
                        .color(WARNING),
                    );
                }
                if group.linked {
                    ui.label(
                        RichText::new("Some paths are hard links to the same file.").color(WARNING),
                    );
                }
            }
        }
    }
}

fn selected_size(totals: Totals) -> String {
    format!(
        "{} selected · {}",
        totals.selected,
        format_size(totals.selected_bytes)
    )
}

fn group_size(totals: Totals, inspecting: bool) -> String {
    if inspecting {
        return selected_size(totals);
    }
    let noun = if totals.count == 1 { "file" } else { "files" };
    format!("{} {noun} · {}", totals.count, format_size(totals.bytes))
}
