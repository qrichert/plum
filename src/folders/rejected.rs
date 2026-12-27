//! Select rejected files across pages and inspect the chosen paths.

use std::path::Path;

use eframe::egui::{self, Button, Checkbox, Key, RichText, TextWrapMode, Ui};

use super::{SECONDARY, WARNING};
use crate::catalog::{Rejection, Saved, Selection, Totals, format_size};
use crate::library::{Command, Inspection, Snapshot};

/// Return whether the list is ready to draw below the controls.
pub(super) fn header(
    ui: &mut Ui,
    state: &Snapshot,
    busy: bool,
    refresh: &egui::Response,
    command: &mut Option<Command>,
) -> bool {
    let inspecting = state.inspection.is_some();
    let id = ui.make_persistent_id("inspecting");
    let changed = ui.data_mut(|data| {
        let previous = data.get_temp::<bool>(id).unwrap_or_default();
        data.insert_temp(id, inspecting);
        previous != inspecting
    });
    let totals = state.selection;
    if let Some(inspection) = state.inspection {
        let checking = matches!(inspection, Inspection::Checking { .. });
        ui.horizontal_wrapped(|ui| {
            let label = if checking {
                "Cancel"
            } else {
                "Back to selection"
            };
            let back = ui.add_enabled(!busy, Button::new(label));
            if changed {
                back.request_focus();
            }
            // Consume Escape here so closing the list keeps fullscreen.
            let escape = !egui::Popup::is_any_open(ui.ctx())
                && ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, Key::Escape));
            if back.clicked() || (!busy && escape) {
                *command = Some(Command::CloseInspection);
            }
            match inspection {
                Inspection::Checking { checked, total } => {
                    ui.label(format!("Checking files… {checked} of {total}"));
                }
                Inspection::Ready(_) => {
                    ui.heading(selected_size(totals));
                }
            }
        });
        return !checking;
    }

    if changed && totals.selected == 0 {
        refresh.request_focus();
    }
    ui.horizontal_wrapped(|ui| {
        ui.heading("Rejected files");
        ui.label(RichText::new("Still on disk").color(SECONDARY));
    });
    if state.scanning {
        ui.label("Selection will be available when scanning finishes.");
    } else if totals.count > 0 {
        ui.horizontal_wrapped(|ui| {
            let all = totals.selected == totals.selectable;
            if ui
                .add_enabled(!busy && !all, Button::new("Select all"))
                .clicked()
            {
                *command = Some(Command::Select(Selection::All, true));
            }
            let enabled = !busy && totals.selected > 0;
            if ui.add_enabled(enabled, Button::new("Clear")).clicked() {
                *command = Some(Command::Select(Selection::All, false));
            }
            let inspect = ui.add_enabled(enabled, Button::new("Inspect selection"));
            if changed && enabled {
                inspect.request_focus();
            }
            if inspect.clicked() {
                *command = Some(Command::Inspect);
            }
            ui.label(if totals.selected > 0 {
                selected_size(totals)
            } else {
                format!("{} of {} selectable", totals.selectable, totals.count)
            });
        });
    }
    true
}

pub(super) fn warnings(ui: &mut Ui, state: &Snapshot) {
    let Some(Inspection::Ready(warnings)) = state.inspection else {
        return;
    };
    ui.label(
        RichText::new("Files remain on disk. Copy counts use the last known fingerprints.")
            .color(SECONDARY),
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
    let Some(parent) = row.path.parent() else {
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
        let mut all = folder.selected > 0 && folder.selected == folder.selectable;
        let partial = folder.selected > 0 && !all;
        let checkbox = ui
            .add_enabled(
                !busy && folder.selectable > 0,
                Checkbox::new(&mut all, title).indeterminate(partial),
            )
            .accessible_name(format!("Select folder {path}"));
        if checkbox.changed() {
            *command = Some(Command::Select(
                Selection::Folder(row.token, row.path.clone()),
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
    let path = row.path.display().to_string();
    if inspecting {
        ui.label(path);
    } else {
        let mut selected = details.selected;
        let checkbox = ui
            .add_enabled(
                !busy && details.issue.is_none(),
                Checkbox::new(&mut selected, &path),
            )
            .accessible_name(format!("Select file {path}"));
        if checkbox.changed() {
            *command = Some(Command::Select(
                Selection::File(row.token, row.path.clone()),
                selected,
            ));
        }
        if checkbox.gained_focus() {
            checkbox.scroll_to_me(None);
        }
    }
    ui.label(
        RichText::new(format_size(details.size))
            .size(12.0)
            .color(SECONDARY),
    );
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
